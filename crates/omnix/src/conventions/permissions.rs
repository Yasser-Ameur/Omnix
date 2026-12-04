//! `permissions.allow`, `ask`, `deny`: the rule grammar `Tool`,
//! `Tool(specifier)`, `Tool(param:value)` (`docs/omnix.md` 4.15), matched
//! against Omnix's own tool names so a rule file written for either harness
//! keeps meaning what it meant.

use std::path::Path;

use regex::Regex;
use serde_json::Value;

use super::instructions::glob_matches;
use super::settings::PermissionsSettings;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Ask(String),
    Deny(String),
}

#[derive(Debug, Clone)]
struct Rule {
    raw: String,
    tool: String,
    specifier: Option<String>,
}

fn parse_rule(raw: &str) -> Rule {
    let raw = raw.trim();
    if let Some(open) = raw.find('(')
        && raw.ends_with(')')
    {
        return Rule {
            raw: raw.to_string(),
            tool: raw[..open].to_string(),
            specifier: Some(raw[open + 1..raw.len() - 1].to_string()),
        };
    }
    Rule {
        raw: raw.to_string(),
        tool: raw.to_string(),
        specifier: None,
    }
}

/// The ONE Claude Code <-> Omnix tool-name table (`docs/omnix.md` 4.15).
/// Both directions are derived from this single list: `canonical` (Claude ->
/// Omnix, for matching a `permissions.allow/ask/deny` rule written in either
/// spelling) and `claude_name` (Omnix -> Claude, for `conventions::mod::Governed`
/// to hand a workspace's own hooks the tool name they were written to match,
/// e.g. `Bash|PowerShell`, `Edit|Write`). A rule or a hook written for either
/// harness keeps meaning what it meant. Where several Claude names collapse
/// onto one Omnix tool (`Edit`/`Write`/`MultiEdit` -> `apply_patch`,
/// `Bash`/`PowerShell` -> `run_command`), `claude_name` returns the first
/// entry, `Edit` and `Bash`, so a matcher naming only `PowerShell` does not
/// fire on a `run_command` call (a patch reaches the hooks per file as
/// `Write` or `Edit` through `claude_tool_inputs`), as Claude Code's own
/// exact matcher never fires its PowerShell hooks on a Bash call; such a
/// matcher is named in a `settings` notice (`NEVER_HOOK_SUBJECTS`,
/// `hooks::matcher_never_matches`). `Task` is different: Claude
/// Code still answers to it as the Agent tool's old name, and `hooks.rs`
/// fires a `Task` matcher for `Agent` the same way.
const TOOL_NAMES: &[(&str, &str)] = &[
    ("Read", "read_file"),
    ("Edit", "apply_patch"),
    ("Write", "apply_patch"),
    ("MultiEdit", "apply_patch"),
    ("Bash", "run_command"),
    ("PowerShell", "run_command"),
    ("Grep", "grep_files"),
    ("Glob", "list_dir"),
    ("Agent", "spawn_agent"),
    ("Task", "spawn_agent"),
    ("Monitor", "monitor"),
];

/// Claude Code tool names no hook here ever reads as its `tool_name` (its
/// tools reference, code.claude.com/docs/en/tools-reference, read
/// 2026-11-26, plus the retired `MultiEdit` of `TOOL_NAMES`): Omnix has no
/// PowerShell tool (`run_command` is `Bash`), and a patch is `Edit` or
/// `Write`, a notebook's included, since Claude Code's `NotebookEdit` takes
/// a cell id and source that a text patch does not carry. The rest have no
/// Omnix tool at all; `agent_send` and a job's stop are Omnix's own shapes,
/// not `SendMessage` or `TaskStop`.
pub(crate) const NEVER_HOOK_SUBJECTS: &[&str] = &[
    "PowerShell",
    "MultiEdit",
    "NotebookEdit",
    "Artifact",
    "AskUserQuestion",
    "CronCreate",
    "CronDelete",
    "CronList",
    "EndConversation",
    "EnterPlanMode",
    "EnterWorktree",
    "ExitPlanMode",
    "ExitWorktree",
    "LSP",
    "ListAgents",
    "ListMcpResourcesTool",
    "ListPlugins",
    "ListSkills",
    "PushNotification",
    "REPL",
    "ReadMcpResourceTool",
    "RemoteTrigger",
    "ReportFindings",
    "ScheduleWakeup",
    "SearchPlugins",
    "SearchSkills",
    "SendFeedback",
    "SendMessage",
    "SendUserFile",
    "ShareOnboardingGuide",
    "SubagentHandback",
    "SuggestPluginInstall",
    "SuggestSkills",
    "TaskCreate",
    "TaskGet",
    "TaskList",
    "TaskOutput",
    "TaskStop",
    "TaskUpdate",
    "TodoWrite",
    "ToolSearch",
    "WaitForMcpServers",
    "WebFetch",
    "WebSearch",
    "Workflow",
];

/// Claude Code's tool names mapped onto Omnix's, so a rule written as `Read`
/// matches a call to `read_file` and vice versa.
pub(crate) fn canonical(name: &str) -> &str {
    // A fork child is a spawn, so every `Agent`
    // rule and mode that governs `spawn_agent` governs `agent_fork` too.
    if name == crate::tools::spawn::FORK {
        return "spawn_agent";
    }
    TOOL_NAMES
        .iter()
        .find(|(claude, _)| *claude == name)
        .map(|(_, omnix)| *omnix)
        .unwrap_or(name)
}

/// Every Claude Code name that maps onto `omnix_name` (`apply_patch` is
/// `Edit`, `Write` and `MultiEdit`); empty for a name with none.
pub(crate) fn claude_names(omnix_name: &str) -> Vec<&'static str> {
    TOOL_NAMES
        .iter()
        .filter(|(_, omnix)| *omnix == omnix_name)
        .map(|(claude, _)| *claude)
        .collect()
}

/// Omnix's own tool name mapped back onto the Claude Code spelling a
/// workspace's hooks match against. A name with no entry (e.g. `recall`,
/// `skills_list`, tools Claude Code has no equivalent for) passes through
/// unchanged, same as `canonical`.
pub fn claude_name(omnix_name: &str) -> &str {
    TOOL_NAMES
        .iter()
        .find(|(_, omnix)| *omnix == omnix_name)
        .map(|(claude, _)| *claude)
        .unwrap_or(omnix_name)
}

/// Reshapes an Omnix tool's result into the `tool_response` Claude Code
/// hands PostToolUse for the same tool: Read's `{type, file: {filePath,
/// content, numLines, startLine, totalLines}}`, whose `file.content` a
/// scanning hook reads unescaped, Bash's `{stdout, stderr,
/// interrupted, isImage}`, and Agent's `{content: [{type, text}], agentId}`.
/// Anything else passes through unchanged.
pub(crate) fn claude_tool_response(omnix_name: &str, output: &Value, cwd: &Path) -> Value {
    match omnix_name {
        "read_file" => {
            let content = output["content"].as_str().unwrap_or_default();
            serde_json::json!({
                "type": "text",
                "file": {
                    "filePath": output["path"]
                        .as_str()
                        .map_or(Value::Null, |p| Value::String(absolute_under(cwd, p))),
                    "content": content,
                    "numLines": content.lines().count(),
                    "startLine": output["offset"].as_u64().unwrap_or(0) + 1,
                    "totalLines": output["total_lines"],
                },
            })
        }
        // `run_command` returns `{exit_code, output, is_error}` with stdout
        // and stderr already merged, so the whole text is
        // `stdout`, where a hook scanning command output reads it.
        "run_command" => {
            let text = output["output"].as_str().unwrap_or_default();
            serde_json::json!({
                "stdout": text,
                "stderr": "",
                "interrupted": text.starts_with("Timed out after"),
                "isImage": false,
            })
        }
        // The Agent tool's: the child's answer as a text block (none yet
        // for a background spawn), and the child's id as `agentId`.
        "spawn_agent" => serde_json::json!({
            "content": output["text"]
                .as_str()
                .map(|text| vec![serde_json::json!({"type": "text", "text": text})])
                .unwrap_or_default(),
            "agentId": output["child_id"],
        }),
        // An MCP tool's: the server's own content blocks,
        // `{content: [...]}`, as Claude Code hands its PostToolUse.
        name if name.starts_with("mcp__") => serde_json::json!({
            "content": output.get("content").cloned().unwrap_or_else(|| serde_json::json!([])),
        }),
        _ => output.clone(),
    }
}

/// Reshapes an Omnix tool call's own arguments into the field names a
/// workspace's Claude-Code-authored hooks read (`tool_input.command`,
/// `tool_input.file_path`, `docs/omnix.md` 4.15's hooks bridge). Anything
/// without a known shape passes through unchanged; an `apply_patch` is
/// `claude_tool_inputs`' own.
fn claude_tool_input(omnix_name: &str, input: &Value, cwd: &Path) -> Value {
    match omnix_name {
        "run_command" => {
            // The words the tool runs (`run_command::argv`: an array, or a
            // string it splits), so a string `command` is never seen empty.
            let command = crate::tools::run_command::argv(input)
                .unwrap_or_default()
                .join(" ");
            let mut obj = serde_json::Map::new();
            obj.insert("command".into(), Value::String(command));
            // A job call's own fields, so a hook can
            // tell a job start, read or stop from a plain command.
            for key in ["background", "job_id", "stop", "timeout_secs"] {
                if let Some(v) = input.get(key) {
                    obj.insert(key.into(), v.clone());
                }
            }
            Value::Object(obj)
        }
        // Claude Code's Monitor `command` is one
        // shell line, which a hook matching `Bash` reads as Bash's; the
        // monitor's own fields as given.
        // A call naming `stop` is a stop whatever else it names
        // (`monitor::call`), shown as it came.
        "monitor"
            if input.get("command").is_some()
                && !input.get("stop").is_some_and(Value::is_string) =>
        {
            let command = quoted_line(&crate::tools::run_command::argv(input).unwrap_or_default());
            let mut obj = serde_json::Map::new();
            obj.insert("command".into(), Value::String(command));
            for key in ["description", "timeout_ms", "max_events"] {
                if let Some(v) = input.get(key) {
                    obj.insert(key.into(), v.clone());
                }
            }
            Value::Object(obj)
        }
        // Always a `file_path`, as Claude Code always sends one: empty for
        // a call that named no path, which the tool refuses. A range's
        // `offset` and `limit` as given.
        "read_file" => {
            let file_path = match input.get("path").and_then(Value::as_str) {
                Some(path) => absolute_under(cwd, path),
                None => String::new(),
            };
            let mut obj = serde_json::Map::new();
            obj.insert("file_path".into(), Value::String(file_path));
            for key in ["offset", "limit"] {
                if let Some(v) = input.get(key) {
                    obj.insert(key.into(), v.clone());
                }
            }
            Value::Object(obj)
        }
        // Claude Code's Agent input: `prompt` for the task, and
        // `subagent_type`, `description`, `isolation`, `run_in_background`
        // as given. A batch has no `prompt`: its `tasks` pass as they came,
        // each with its own `prompt`.
        "spawn_agent" => {
            let mut obj = serde_json::Map::new();
            if let Some(task) = input.get("task").or_else(|| input.get("prompt")) {
                obj.insert("prompt".into(), task.clone());
            }
            for key in ["subagent_type", "description", "isolation", "tasks"] {
                if let Some(v) = input.get(key) {
                    obj.insert(key.into(), v.clone());
                }
            }
            if let Some(v) = input
                .get("background")
                .or_else(|| input.get("run_in_background"))
            {
                obj.insert("run_in_background".into(), v.clone());
            }
            Value::Object(obj)
        }
        _ => input.clone(),
    }
}

/// `words` as one line `run_command::split_words` reads back into the same
/// words: a word holding
/// whitespace or a quote, or an empty one, is double quoted, each `"` in it
/// set apart as `'"'`, since a quote there takes no escape.
fn quoted_line(words: &[String]) -> String {
    words
        .iter()
        .map(|w| {
            if !w.is_empty()
                && !w
                    .chars()
                    .any(|c| c.is_whitespace() || c == '"' || c == '\'')
            {
                return w.clone();
            }
            let mut out = String::from("\"");
            for c in w.chars() {
                if c == '"' {
                    out.push_str("\"'\"'\"");
                } else {
                    out.push(c);
                }
            }
            out.push('"');
            out
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Every `(tool, input)` a workspace's hooks should judge for one call, the
/// tool in Claude Code's spelling. An `apply_patch` writes several files
/// (each section's, and a `*** Move to:` destination), so it becomes the
/// Claude Code call that would write each one, with the text it writes
/// (`apply_patch::claude_writes`): an Add a `Write` with its `content`, an
/// Update an `Edit` with its `old_string` and `new_string`, a Delete an
/// `Edit` with both empty. A hook that refuses any one of them must see it,
/// and a hook that scans what is written must see the text. Any other tool is its one `claude_tool_input`. A
/// `file_path` is absolute, normalised under `cwd` and resolved where it
/// lands (`landing`), as Claude Code hands its own hooks one.
pub(crate) fn claude_tool_inputs<'a>(
    omnix_name: &'a str,
    input: &Value,
    cwd: &Path,
) -> Vec<(&'a str, Value)> {
    // Claude Code's Skill tool, which takes the skill's name as `skill`, so
    // a hook written for `Skill` fires on `skill_view` and reads what it
    // would read there. `skills_list` has no Claude Code counterpart.
    if omnix_name == "skill_view" {
        let skill = input.get("skill").or_else(|| input.get("name"));
        return vec![("Skill", serde_json::json!({ "skill": skill }))];
    }
    if omnix_name != "apply_patch" {
        return vec![(
            claude_name(omnix_name),
            claude_tool_input(omnix_name, input, cwd),
        )];
    }
    let patch = input.get("patch").and_then(Value::as_str).unwrap_or("");
    // An `Edit` always carries its three fields, as Claude Code's does.
    let blank = || serde_json::json!({"old_string": "", "new_string": ""});
    let writes = crate::tools::apply_patch::claude_writes(patch).unwrap_or_else(|| {
        // A patch that does not parse is refused by the tool; its paths
        // are still judged, so a hook that refuses a path by name fires.
        patch_paths(patch)
            .into_iter()
            .map(|path| ("Edit", path, blank()))
            .collect()
    });
    if writes.is_empty() {
        let mut edit = blank();
        edit["file_path"] = Value::String(String::new());
        return vec![("Edit", edit)];
    }
    writes
        .into_iter()
        .map(|(tool, path, mut fields)| {
            fields["file_path"] = Value::String(absolute_under(cwd, &path));
            (tool, fields)
        })
        .collect()
}

/// `path` joined onto `cwd` unless already absolute, normalised
/// (`normalize_lexical`) and resolved where it lands (`landing`), in the
/// platform's own separator.
fn absolute_under(cwd: &Path, path: &str) -> String {
    let given = to_slash(path);
    let joined = if is_absolute_str(&given) {
        given
    } else {
        format!("{}/{given}", to_slash(&cwd.to_string_lossy()))
    };
    let normal = landing(&normalize_lexical(&joined));
    if cfg!(windows) {
        normal.replace('/', "\\")
    } else {
        normal
    }
}

/// Every path a Codex-format patch (`apply_patch.rs`) writes, in order: each
/// `*** Add File:`, `*** Update File:` and `*** Delete File:` path, and
/// every `*** Move to:` destination.
pub(crate) fn patch_paths(patch: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in patch.lines() {
        for prefix in [
            "*** Add File: ",
            "*** Update File: ",
            "*** Delete File: ",
            "*** Move to: ",
        ] {
            if let Some(path) = line.strip_prefix(prefix) {
                paths.push(path.trim().to_string());
            }
        }
    }
    paths
}

/// `permissions.allow`, `ask` and `deny`, one list per settings file
/// (`PermissionsSettings::levels`), plus the mode a non matching call
/// falls back to. A rule matches at any level, and a `!rule` cancels only
/// a match of its own file, so no file can cancel another's deny.
pub struct Rules {
    allow: Vec<Vec<Rule>>,
    ask: Vec<Vec<Rule>>,
    deny: Vec<Vec<Rule>>,
    default_mode: String,
    /// A settings file was refused (`PermissionsSettings::refused`): every
    /// call no deny rule refuses parks, readers included, and every mode
    /// reads as `default`.
    refused: bool,
    /// `disableBypassPermissionsMode: "disable"` in any file.
    bypass_disabled: bool,
    /// `disableAutoMode: "disable"` in any file.
    auto_disabled: bool,
    /// `permissions.additionalDirectories`, joined across files: the roots
    /// beside the cwd an auto mode call may touch without always asking.
    additional_directories: Vec<String>,
    /// MCP tools whose server marks them `readOnlyHint: true`, and those
    /// it marks `destructiveHint: true` (`with_mcp_hints`).
    mcp_readers: std::collections::HashSet<String>,
    mcp_destructive: std::collections::HashSet<String>,
    /// An MCP tool's exposed name, when a clash or the length cap gave it
    /// a sha1 suffix, mapped to its plain `mcp__<server>__<tool>`: a rule
    /// naming the plain name binds it too (`with_mcp_aliases`).
    mcp_aliases: std::collections::HashMap<String, String>,
}

impl Rules {
    /// The MCP tools a server annotated: under `dontAsk`
    /// and `auto` a `readOnlyHint` tool no rule names runs as a reader does,
    /// and under `auto` a `destructiveHint` tool always asks, its classifier
    /// only able to deny it, as an ask rule's call. An unannotated tool asks
    /// like any other writer. Hints are the server's claim and move only
    /// whether a call asks; a deny rule still refuses.
    pub fn with_mcp_hints(
        mut self,
        readers: std::collections::HashSet<String>,
        destructive: std::collections::HashSet<String>,
    ) -> Rules {
        self.mcp_readers = readers;
        self.mcp_destructive = destructive;
        self
    }

    /// The plain names of MCP tools exposed under a sha1 suffixed name
    /// (`mcp_client::McpTools::aliases`), so a rule naming the plain name
    /// (`deny: ["mcp__srv__a_very_long_tool"]`) still binds the call.
    pub fn with_mcp_aliases(mut self, aliases: std::collections::HashMap<String, String>) -> Rules {
        self.mcp_aliases = aliases;
        self
    }

    /// Whether any level of `levels` names the call, under its own name or
    /// its plain MCP name.
    fn names(&self, levels: &[Vec<Rule>], tool: &str, input: &Value, cwd: &Path) -> bool {
        any_level(levels, tool, input, cwd)
            || self
                .mcp_aliases
                .get(tool)
                .is_some_and(|plain| any_level(levels, plain, input, cwd))
    }

    /// The resolved default permission mode (`default`, `plan`,
    /// `acceptEdits`, `dontAsk`, `bypassPermissions`), for a client to show
    /// (`docs/omnix.md` 4.10's `mode` session field) without re-deriving the
    /// same fallback `from_settings` already applied.
    pub fn mode(&self) -> &str {
        &self.default_mode
    }

    /// Whether the call only reads, as a mod's `tool.check` reads
    /// `e.isReadOnly` (Claude Code 2.1.304): a reader (`is_reader`, a
    /// search of every project excepted), an MCP tool its server marks
    /// `readOnlyHint`, or a spawn, which Claude Code reports read only though
    /// its child runs tools. A shell command never is: Claude Code's read
    /// only command check is not ported.
    pub fn reads(&self, tool: &str, input: &Value) -> bool {
        let canonical_tool = canonical(tool);
        (is_reader(canonical_tool) && !searches_every_project(canonical_tool, input))
            || self.mcp_readers.contains(tool)
            || canonical_tool == "spawn_agent"
    }

    /// Whether a settings file was refused (`PermissionsSettings::refused`):
    /// every call no deny rule refuses parks, and no hook's allow skips it.
    pub fn refused(&self) -> bool {
        self.refused
    }

    /// Overrides the resolved default mode for one turn (`serve.rs`'s `POST
    /// /sessions/{id}/turns` `mode` field, `docs/omnix.md` 4.10): the allow/ask/deny rule lists are unchanged, only
    /// the fallback an unmatched call gets (`default_decision`) moves to
    /// `mode` for this call.
    ///
    /// Every mode passes through `cap`, the session's and a turn's alike.
    pub fn with_mode(mut self, mode: impl Into<String>) -> Rules {
        self.default_mode = self.cap(mode.into());
        self
    }

    /// Every deny rule of every file, as written, for the auto mode
    /// classifier to read.
    pub fn deny_rules(&self) -> Vec<String> {
        self.deny.iter().flatten().map(|r| r.raw.clone()).collect()
    }

    /// Every ask rule of every file, as written.
    pub fn ask_rules(&self) -> Vec<String> {
        self.ask.iter().flatten().map(|r| r.raw.clone()).collect()
    }

    /// `permissions.additionalDirectories`, as written.
    pub fn additional_directories(&self) -> &[String] {
        &self.additional_directories
    }

    /// While a settings file is refused, every mode reads as `default`
    /// (`decide_one` parks every call no deny rule refuses); under
    /// `disableBypassPermissionsMode`, `bypassPermissions` runs as
    /// `default`, and under `disableAutoMode`, `auto` does, as Claude Code starts such a session in Manual.
    fn cap(&self, mode: String) -> String {
        if self.refused
            || (self.bypass_disabled && mode == "bypassPermissions")
            || (self.auto_disabled && mode == "auto")
        {
            "default".to_string()
        } else {
            mode
        }
    }

    pub fn from_settings(settings: &PermissionsSettings) -> Rules {
        let parse = |rules: &[String]| rules.iter().map(|s| parse_rule(s)).collect::<Vec<_>>();
        let (allow, ask, deny) = if settings.levels.is_empty() {
            (
                vec![parse(&settings.allow)],
                vec![parse(&settings.ask)],
                vec![parse(&settings.deny)],
            )
        } else {
            let levels = &settings.levels;
            (
                levels.iter().map(|l| parse(&l.allow)).collect(),
                levels.iter().map(|l| parse(&l.ask)).collect(),
                levels.iter().map(|l| parse(&l.deny)).collect(),
            )
        };
        let mut rules = Rules {
            allow,
            ask,
            deny,
            default_mode: String::new(),
            refused: settings.refused,
            bypass_disabled: settings.disable_bypass_permissions_mode.as_deref() == Some("disable"),
            auto_disabled: settings.disable_auto_mode.as_deref() == Some("disable"),
            additional_directories: settings.additional_directories.clone(),
            mcp_readers: Default::default(),
            mcp_destructive: Default::default(),
            mcp_aliases: Default::default(),
        };
        rules.default_mode = rules.cap(
            settings
                .default_mode
                .clone()
                .unwrap_or_else(|| "default".to_string()),
        );
        rules
    }

    /// Deny, then ask, then allow, then the default mode's fallback
    /// (`docs/omnix.md` 4.15). A rule's own `!pattern` carves an exception
    /// out of a preceding match in the same list.
    ///
    /// An `apply_patch` is judged once per path it writes (`patch_paths`,
    /// a `*** Move to:` destination included): any deny wins, then any ask,
    /// and it is allowed only when every path is.
    ///
    /// A string command is judged twice, and a wrapped one more (`judged`).
    pub fn decide(&self, tool: &str, input: &Value, cwd: &Path) -> Decision {
        self.judged(tool, input, cwd)
    }

    /// A `run_command` or `monitor` command given as a
    /// string is decided as its raw text and as the words the tool runs
    /// (`run_command::argv`, the array reading), and the stricter decision
    /// stands: the words' on a tie, so a reason names what runs. Any other
    /// input is decided once, as given. A
    /// deny rule naming a wrapped reading (`wrapped_rule`) denies,
    /// and an ask rule naming one asks where those readings allowed, under
    /// dontAsk denies, as an ask rule's call does; nothing else is judged
    /// on a wrapped reading, so an allow rule on a wrapper keeps allowing.
    fn judged(&self, tool: &str, input: &Value, cwd: &Path) -> Decision {
        let raw = self.decide_as_given(tool, input, cwd);
        let decision = match words_reading(tool, input) {
            Some(words) => {
                let by_words = self.decide_as_given(tool, &words, cwd);
                if strictness(&by_words) >= strictness(&raw) {
                    by_words
                } else {
                    raw
                }
            }
            None => raw,
        };
        match self.wrapped_rule(tool, input, cwd) {
            Some(Wrapped::Deny) if !matches!(decision, Decision::Deny(_)) => {
                Decision::Deny(format!("`{tool}` is denied by a permissions rule"))
            }
            Some(Wrapped::TooDeep) if !matches!(decision, Decision::Deny(_)) => Decision::Deny(
                format!("`{tool}` is wrapped too deeply to check against the deny rules"),
            ),
            Some(Wrapped::Ask) if decision == Decision::Allow => {
                if self.default_mode == "dontAsk" {
                    Decision::Deny(format!(
                        "`{tool}` would ask for permission, and dontAsk mode denies it"
                    ))
                } else {
                    Decision::Ask(format!("ask:{tool}"))
                }
            }
            _ => decision,
        }
    }

    /// Whether a deny rule, else an ask rule, names any reading of a
    /// command through a wrapper or another spelling (`wrapped_readings`),
    /// each list read with its `!` exceptions as `matches_list` reads it.
    /// A file's list whose own `!` exception matches the
    /// command as written (its raw or its words reading, `excepts`) is not
    /// read on its wrapped readings, so deny `Bash(*)` with
    /// `!Bash(sudo apt *)` still frees `sudo apt update`. Command tools have
    /// no MCP alias, so `names`' alias lookup is not needed here.
    /// When the readings stopped at a bound (`wrapped_readings`' cut)
    /// a live list holding any rule for the tool's commands (`binds`)
    /// fails closed, the deny list as `TooDeep`, the ask list as `Ask`.
    fn wrapped_rule(&self, tool: &str, input: &Value, cwd: &Path) -> Option<Wrapped> {
        let (readings, cut) = wrapped_readings(tool, input);
        if readings.is_empty() {
            return None;
        }
        let words = words_reading(tool, input);
        let as_written: Vec<&Value> = std::iter::once(input).chain(words.as_ref()).collect();
        let live = |rules: &&Vec<Rule>| !as_written.iter().any(|w| excepts(rules, tool, w, cwd));
        let named = |levels: &[Vec<Rule>]| {
            levels
                .iter()
                .filter(live)
                .any(|rules| readings.iter().any(|r| matches_list(rules, tool, r, cwd)))
        };
        let bound = |levels: &[Vec<Rule>]| {
            cut && levels.iter().filter(live).any(|rules| binds(rules, tool))
        };
        if named(&self.deny) {
            Some(Wrapped::Deny)
        } else if bound(&self.deny) {
            Some(Wrapped::TooDeep)
        } else if named(&self.ask) || bound(&self.ask) {
            Some(Wrapped::Ask)
        } else {
            None
        }
    }

    fn decide_as_given(&self, tool: &str, input: &Value, cwd: &Path) -> Decision {
        // A monitor's bare stop runs
        // nothing, so no rule and no mode asks about it or refuses it.
        if crate::tools::monitor::is_stop(canonical(tool), input) {
            return Decision::Allow;
        }
        if canonical(tool) == "apply_patch"
            && let Some(patch) = input.get("patch").and_then(Value::as_str)
        {
            let paths = patch_paths(patch);
            if !paths.is_empty() {
                let decisions: Vec<Decision> = paths
                    .iter()
                    .map(|path| self.decide_one(tool, &serde_json::json!({"path": path}), cwd))
                    .collect();
                return decisions
                    .iter()
                    .find(|d| matches!(d, Decision::Deny(_)))
                    .or_else(|| decisions.iter().find(|d| matches!(d, Decision::Ask(_))))
                    .cloned()
                    .unwrap_or(Decision::Allow);
            }
        }
        self.decide_one(tool, input, cwd)
    }

    /// Under `dontAsk` a call that would prompt (an ask rule's, or an
    /// unmatched call's fallback) is denied instead, as Claude Code's
    /// permission modes doc says: nobody is asked.
    fn decide_one(&self, tool: &str, input: &Value, cwd: &Path) -> Decision {
        if self.names(&self.deny, tool, input, cwd) {
            return Decision::Deny(format!("`{tool}` is denied by a permissions rule"));
        }
        // A refused settings file's own deny rules may be lost, so nothing
        // runs unasked, not even a reader.
        if self.refused {
            return Decision::Ask(format!("ask:{tool}"));
        }
        let decision = if self.names(&self.ask, tool, input, cwd) {
            Decision::Ask(format!("ask:{tool}"))
        } else if self.names(&self.allow, tool, input, cwd) {
            Decision::Allow
        } else {
            self.default_decision(tool, input)
        };
        match decision {
            Decision::Ask(_) if self.default_mode == "dontAsk" => Decision::Deny(format!(
                "`{tool}` would ask for permission, and dontAsk mode denies it"
            )),
            other => other,
        }
    }

    /// Whether a deny rule names this call: its refusal is the rule's own,
    /// not the mode's. Any reading of a command (`judged`).
    pub fn deny_rule(&self, tool: &str, input: &Value, cwd: &Path) -> bool {
        self.names(&self.deny, tool, input, cwd)
            || words_reading(tool, input).is_some_and(|w| self.names(&self.deny, tool, &w, cwd))
            || matches!(
                self.wrapped_rule(tool, input, cwd),
                Some(Wrapped::Deny | Wrapped::TooDeep)
            )
    }

    /// Whether an ask rule names this call (and no deny rule wins over it):
    /// the prompt Claude Code keeps above any earlier "allow" for the tool.
    /// Any reading of a command (`judged`).
    pub fn asks(&self, tool: &str, input: &Value, cwd: &Path) -> bool {
        self.asks_as_given(tool, input, cwd)
            || words_reading(tool, input).is_some_and(|w| self.asks_as_given(tool, &w, cwd))
            || self.wrapped_rule(tool, input, cwd) == Some(Wrapped::Ask)
    }

    fn asks_as_given(&self, tool: &str, input: &Value, cwd: &Path) -> bool {
        !self.names(&self.deny, tool, input, cwd)
            && (self.names(&self.ask, tool, input, cwd)
                || (self.default_mode == "auto" && self.mcp_destructive.contains(tool)))
    }

    /// The fallback for a tool call no rule named, per mode. Not written
    /// down anywhere but here: Claude Code's modes assume an interactive
    /// user to ask; a harness with nobody to ask needs its own sensible
    /// reading of each one.
    ///
    /// | mode | unmatched tool call |
    /// |---|---|
    /// | default | Allow for a reader (`is_reader`, a `session_search` of every project excepted), Ask otherwise (the safest default without a rule) |
    /// | plan | Deny (planning is read only; nothing unnamed mutates) |
    /// | acceptEdits | Allow for a file tool (`apply_patch`, `read_file`, `list_dir`, `grep_files`), Ask otherwise |
    /// | dontAsk | as default, an MCP tool marked `readOnlyHint` allowed, then any Ask becomes Deny (`decide_one`): readers and allowed calls run, nothing prompts |
    /// | auto | as default here, an MCP tool marked `readOnlyHint` allowed; `Governed` then hands each call that would ask to the classifier (`conventions::auto`), which allows, asks or denies it, and only denies one marked `destructiveHint` (`asks`) |
    /// | bypassPermissions | Allow |
    fn default_decision(&self, tool: &str, input: &Value) -> Decision {
        let canonical_tool = canonical(tool);
        // A search of every project's
        // sessions reads what this project's rules never saw, so it is no
        // reader.
        let reader = is_reader(canonical_tool) && !searches_every_project(canonical_tool, input);
        match self.default_mode.as_str() {
            "plan" => Decision::Deny(format!("`{tool}` is not allowed while planning")),
            "acceptEdits" => {
                if matches!(
                    canonical_tool,
                    "apply_patch" | "read_file" | "list_dir" | "grep_files"
                ) {
                    Decision::Allow
                } else {
                    Decision::Ask(format!("ask:{tool}"))
                }
            }
            "bypassPermissions" => Decision::Allow,
            "dontAsk" | "auto" if self.mcp_readers.contains(tool) => Decision::Allow,
            // Claude Code's default mode runs read only tools without a
            // prompt; only a tool that changes something asks.
            _ if reader => Decision::Allow,
            _ => Decision::Ask(format!("ask:{tool}")),
        }
    }
}

/// The tools that read and never change anything, which no permission mode
/// prompts for on its own (a deny rule still removes them).
pub(crate) fn is_reader(canonical_tool: &str) -> bool {
    matches!(
        canonical_tool,
        "read_file"
            | "list_dir"
            | "grep_files"
            | "skills_list"
            | "skill_view"
            | "recall"
            | "session_search"
            | "agent_wait"
    )
}

/// A `session_search` call asking for every project's sessions
/// (`project: "all"`), which asks where a search of the
/// session's own folder would not.
pub fn searches_every_project(canonical_tool: &str, input: &Value) -> bool {
    canonical_tool == "session_search"
        && input.get("project").and_then(Value::as_str) == Some("all")
}

/// A string `command` of `run_command` or `monitor` as the array of the
/// words the tool runs (`run_command::argv`); `None` for any other input.
fn words_reading(tool: &str, input: &Value) -> Option<Value> {
    if !matches!(canonical(tool), "run_command" | crate::tools::monitor::NAME)
        || !input.get("command").is_some_and(Value::is_string)
    {
        return None;
    }
    let mut words = input.clone();
    words["command"] = crate::tools::run_command::argv(input)?.into();
    Some(words)
}

/// The rule list that names a wrapped reading (`Rules::wrapped_rule`), or
/// a deny list that fails closed on readings cut at a bound (`TooDeep`).
#[derive(PartialEq)]
enum Wrapped {
    Deny,
    TooDeep,
    Ask,
}

/// Whether `rules` holds a rule, exceptions aside, that could name a
/// command of `tool`: a `Bash(...)` rule, or for a monitor a `Monitor(...)`
/// one too (`rule_matches`).
fn binds(rules: &[Rule], tool: &str) -> bool {
    rules.iter().any(|rule| {
        !rule.raw.starts_with('!')
            && (canonical(&rule.tool) == "run_command"
                || (tool == crate::tools::monitor::NAME
                    && canonical(&rule.tool) == crate::tools::monitor::NAME))
    })
}

/// Shell levels `wrapped_into` opens (`bash -c` within `sh -c` within
/// `cmd /c`); a script nested deeper cuts the readings (`Readings::cut`).
const SHELL_DEPTH: usize = 3;

/// Readings one command gives at most, every kind together, shell scripts
/// included, so `env` written ten thousand times costs 64
/// readings, not ten thousand. A command with more cuts the readings
/// (`Readings::cut`), and a rule for commands fails closed
/// on it (`Rules::wrapped_rule`).
const WRAPPED_MAX: usize = 64;

/// The readings found, and whether they stopped at a bound with more to
/// read: one more reading past `WRAPPED_MAX`, or a shell's script at
/// `SHELL_DEPTH`.
#[derive(Default)]
struct Readings {
    found: Vec<Vec<String>>,
    cut: bool,
}

impl Readings {
    /// Keeps a reading under the cap; past it marks the readings cut and
    /// returns false.
    fn push(&mut self, reading: Vec<String>) -> bool {
        if self.found.len() >= WRAPPED_MAX {
            self.cut = true;
            return false;
        }
        self.found.push(reading);
        true
    }
}

/// The further readings of a `run_command` or
/// `monitor` command, string or array: each program its words run after a
/// wrapper (`unwrapped`), under its file name (`program_name`), or as a
/// shell's script (`shell_scripts`), at most `WRAPPED_MAX`. Each is a call
/// of the same tool whose `command` is that array; none for any other
/// input. The flag is `Readings::cut`.
fn wrapped_readings(tool: &str, input: &Value) -> (Vec<Value>, bool) {
    if !matches!(canonical(tool), "run_command" | crate::tools::monitor::NAME) {
        return (Vec::new(), false);
    }
    let Some(words) = crate::tools::run_command::argv(input) else {
        return (Vec::new(), false);
    };
    let mut readings = Readings::default();
    wrapped_into(&words, 0, &mut readings);
    let found = readings
        .found
        .into_iter()
        .map(|words| {
            let mut reading = input.clone();
            reading["command"] = words.into();
            reading
        })
        .collect();
    (found, readings.cut)
}

/// Pushes every reading of `words` but `words` itself, one wrapper peeled
/// per call. Each call pushes before it recurses, so the recursion is as
/// deep as the cap and the shell depth at most.
fn wrapped_into(words: &[String], depth: usize, readings: &mut Readings) {
    let Some(first) = words.first() else {
        return;
    };
    let name = program_name(first);
    if name != *first {
        let spelled = std::iter::once(name.clone()).chain(words[1..].iter().cloned());
        if !readings.push(spelled.collect()) {
            return;
        }
    }
    let (scripts, scripts_cut) = shell_scripts(words);
    readings.cut |= scripts_cut;
    if !scripts.is_empty() && depth >= SHELL_DEPTH {
        readings.cut = true;
    } else {
        for script in scripts {
            let inner = crate::tools::run_command::split_words(&script);
            if !readings.push(inner.clone()) {
                return;
            }
            wrapped_into(&inner, depth + 1, readings);
        }
    }
    let (starts, starts_cut) = unwrapped(&name, words);
    readings.cut |= starts_cut;
    for (lead, at) in starts {
        let tail = words.get(at..).unwrap_or_default();
        let rest: std::borrow::Cow<[String]> = if lead.is_empty() {
            std::borrow::Cow::Borrowed(tail)
        } else {
            std::borrow::Cow::Owned(lead.into_iter().chain(tail.iter().cloned()).collect())
        };
        if rest.is_empty() {
            continue;
        }
        if !readings.push(rest.to_vec()) {
            return;
        }
        wrapped_into(&rest, depth, readings);
    }
}

/// A program word as its file name (`/bin/rm`, `C:\tools\rm.exe` read
/// `rm`), a trailing `.exe`, `.cmd` or `.bat` dropped; on Windows in ASCII
/// lower case, as Windows finds `RM` as `rm`.
fn program_name(word: &str) -> String {
    let base = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let lower = base.to_ascii_lowercase();
    let base = [".exe", ".cmd", ".bat"]
        .iter()
        .find(|ext| lower.ends_with(*ext))
        .map_or(base, |ext| &base[..base.len() - ext.len()]);
    if base.is_empty() {
        word.to_string()
    } else if cfg!(windows) {
        base.to_ascii_lowercase()
    } else {
        base.to_string()
    }
}

/// The scripts a shell's words may run: `cmd /c|/k` and `powershell|pwsh
/// -c|-Command` with the rest of their words; `sh|bash|zsh|dash|ksh` with
/// `-c` (alone or in a group, `-lc`) its first word past every option,
/// before or after the `-c`: `-x` or `+e` alone, `-o`/`-O`/`+o`/`+O` and
/// `--rcfile`/`--init-file` with a value, one `--` or `-`. An `-o` is read
/// both with and without its value, so either word may be the script. The
/// flag says the scripts were cut at `WRAPPED_MAX` with more to read.
fn shell_scripts(words: &[String]) -> (Vec<String>, bool) {
    let Some(first) = words.first() else {
        return (Vec::new(), false);
    };
    let name = program_name(first);
    let args = &words[1..];
    let rest = |i: usize| vec![args[i + 1..].join(" ")];
    match name.as_str() {
        "sh" | "bash" | "zsh" | "dash" | "ksh" => {}
        "cmd" => {
            let scripts = args
                .iter()
                .position(|a| a.eq_ignore_ascii_case("/c") || a.eq_ignore_ascii_case("/k"))
                .map_or_else(Vec::new, rest);
            return (scripts, false);
        }
        "powershell" | "pwsh" => {
            let scripts = args
                .iter()
                .position(|a| {
                    a.strip_prefix(['-', '/']).is_some_and(|flag| {
                        let flag = flag.to_ascii_lowercase();
                        !flag.is_empty() && "command".starts_with(&flag)
                    })
                })
                .map_or_else(Vec::new, rest);
            return (scripts, false);
        }
        _ => return (Vec::new(), false),
    }
    let mut scripts = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut todo = vec![(0, false)];
    while let Some((i, c)) = todo.pop() {
        if !seen.insert((i, c)) {
            continue;
        }
        if scripts.len() >= WRAPPED_MAX {
            return (scripts, true);
        }
        let Some(arg) = args.get(i) else {
            continue;
        };
        if arg == "--" || arg == "-" {
            if c && let Some(script) = args.get(i + 1) {
                scripts.push(script.clone());
            }
        } else if let Some(long) = arg.strip_prefix("--") {
            let valued = matches!(long, "rcfile" | "init-file");
            todo.push((i + 1 + usize::from(valued), c));
        } else if arg.len() > 1 && arg.starts_with(['-', '+']) {
            let flags = &arg[1..];
            let c = c || (arg.starts_with('-') && flags.contains('c'));
            let values = flags.matches(['o', 'O']).count();
            todo.push((i + 1, c));
            if values > 0 {
                todo.push((i + 1 + values, c));
            }
        } else if c {
            scripts.push(arg.clone());
        }
    }
    (scripts, false)
}

/// A wrapper that runs the rest of its words: its short options that take
/// a value, those whose value is optional and only attached (`xargs -i`),
/// its long options (`true` when it takes a value), its short options
/// after which it runs nothing (`command -v`), and whether `-S` splits its
/// value as its own words (`env`).
struct Wrapper {
    short: &'static str,
    optional: &'static str,
    long: &'static [(&'static str, bool)],
    stops: &'static str,
    splits: bool,
}

/// The wrappers `unwrapped` peels, by program name.
fn wrapper(name: &str) -> Option<Wrapper> {
    let (short, optional, long, stops): (_, _, &[(&str, bool)], _) = match name {
        "env" => (
            "uCSaP",
            "",
            &[
                ("unset", true),
                ("chdir", true),
                ("split-string", true),
                ("argv0", true),
                ("ignore-environment", false),
                ("null", false),
                ("block-signal", false),
                ("default-signal", false),
                ("ignore-signal", false),
                ("list-signal-handling", false),
                ("debug", false),
                ("help", false),
                ("version", false),
            ],
            "",
        ),
        "sudo" => (
            "ugCDprtUTRac",
            "h",
            &[
                ("user", true),
                ("group", true),
                ("close-from", true),
                ("chdir", true),
                ("host", true),
                ("prompt", true),
                ("role", true),
                ("type", true),
                ("other-user", true),
                ("command-timeout", true),
                ("chroot", true),
                ("login-class", true),
                ("set-home", false),
                ("no-update", false),
                ("askpass", false),
                ("background", false),
                ("bell", false),
                ("edit", false),
                ("help", false),
                ("list", false),
                ("login", false),
                ("non-interactive", false),
                ("preserve-env", false),
                ("preserve-groups", false),
                ("remove-timestamp", false),
                ("reset-timestamp", false),
                ("shell", false),
                ("stdin", false),
                ("validate", false),
                ("version", false),
            ],
            "",
        ),
        "doas" => ("uCa", "", &[], ""),
        "nice" => (
            "n",
            "",
            &[("adjustment", true), ("help", false), ("version", false)],
            "",
        ),
        "timeout" => (
            "sk",
            "",
            &[
                ("signal", true),
                ("kill-after", true),
                ("foreground", false),
                ("preserve-status", false),
                ("verbose", false),
                ("help", false),
                ("version", false),
            ],
            "",
        ),
        "stdbuf" => (
            "ioe",
            "",
            &[
                ("input", true),
                ("output", true),
                ("error", true),
                ("help", false),
                ("version", false),
            ],
            "",
        ),
        "time" => (
            "fo",
            "",
            &[
                ("format", true),
                ("output", true),
                ("append", false),
                ("portability", false),
                ("verbose", false),
                ("quiet", false),
                ("help", false),
                ("version", false),
            ],
            "",
        ),
        "xargs" => (
            "adEILnPsJRS",
            "eil",
            &[
                ("arg-file", true),
                ("delimiter", true),
                ("max-args", true),
                ("max-procs", true),
                ("max-chars", true),
                ("process-slot-var", true),
                ("max-lines", false),
                ("replace", false),
                ("eof", false),
                ("null", false),
                ("interactive", false),
                ("no-run-if-empty", false),
                ("open-tty", false),
                ("show-limits", false),
                ("verbose", false),
                ("exit", false),
                ("help", false),
                ("version", false),
            ],
            "",
        ),
        "command" => ("", "", &[], "vV"),
        "nohup" | "busybox" => ("", "", &[], ""),
        _ => return None,
    };
    Some(Wrapper {
        short,
        optional,
        long,
        stops,
        splits: name == "env",
    })
}

/// One reading of an option word of a wrapper, as getopt_long reads it.
enum Opt {
    /// A flag alone, or one whose value is attached.
    Flag,
    /// An option taking a value: attached (`-uA`, `--unset=A`) or the next
    /// word; `split` when the value is `env -S`'s own words.
    Value {
        attached: Option<String>,
        split: bool,
    },
    /// The wrapper runs nothing (`command -v`).
    Stops,
}

/// The readings of one option word: a short cluster (`-iu`, `-n1`) up to
/// its first letter taking a value, a letter with an optional value
/// (`xargs -iI`) read both as taking the rest and as a flag; a long option
/// by its name or an unambiguous prefix (`--uns`), its value after `=` or
/// in the next word, and one no single known option matches read both as
/// a flag alone and as taking the next word.
fn option(spec: &Wrapper, word: &str) -> Vec<Opt> {
    if let Some(body) = word.strip_prefix("--") {
        let (name, value) = match body.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (body, None),
        };
        let exact = spec.long.iter().find(|(long, _)| *long == name);
        let mut prefixed = spec.long.iter().filter(|(long, _)| long.starts_with(name));
        let found = exact.or_else(|| match (prefixed.next(), prefixed.next()) {
            (Some(one), None) => Some(one),
            _ => None,
        });
        return match found {
            Some((long, true)) => vec![Opt::Value {
                attached: value,
                split: spec.splits && *long == "split-string",
            }],
            Some((_, false)) => vec![Opt::Flag],
            None if value.is_some() => vec![Opt::Flag],
            None => vec![
                Opt::Flag,
                Opt::Value {
                    attached: None,
                    split: false,
                },
            ],
        };
    }
    let letters = &word[1..];
    let mut opts = Vec::new();
    for (at, letter) in letters.char_indices() {
        let rest = &letters[at + letter.len_utf8()..];
        if spec.stops.contains(letter) {
            opts.push(Opt::Stops);
            return opts;
        }
        if spec.short.contains(letter) {
            opts.push(Opt::Value {
                attached: (!rest.is_empty()).then(|| rest.to_string()),
                split: spec.splits && letter == 'S',
            });
            return opts;
        }
        if spec.optional.contains(letter) && !rest.is_empty() {
            // The rest is this letter's value.
            opts.push(Opt::Flag);
        }
    }
    opts.push(Opt::Flag);
    opts
}

/// Where the program a leading `VAR=value` or wrapper runs starts in
/// `words`: each `(lead, at)` reads as `lead` then `words[at..]`. `env -S`
/// splices its value, `\_` read as a space, in place of the option as
/// env's own words (`lead` is `env` and those words), so they are read
/// again as env's options and assignments; a lone `-` after env is `-i`.
/// `timeout`'s duration is skipped. A run of `VAR=value` words is one step,
/// so assignments cost one reading however many. Empty
/// when `words` starts with no wrapper or it runs nothing. The flag says
/// the starts were cut at `WRAPPED_MAX` with more to read.
fn unwrapped(name: &str, words: &[String]) -> (Vec<(Vec<String>, usize)>, bool) {
    let assignments = words.iter().take_while(|word| is_assignment(word)).count();
    if assignments > 0 {
        return (vec![(Vec::new(), assignments)], false);
    }
    let Some(spec) = wrapper(name) else {
        return (Vec::new(), false);
    };
    let spliced = |value: &str| {
        std::iter::once("env".to_string())
            .chain(crate::tools::run_command::split_words(
                &value.replace("\\_", " "),
            ))
            .collect::<Vec<_>>()
    };
    // Env reads any word holding `=` among its operands
    // as an assignment, not only a shell identifier's (`1A=x`, `a.b=1`).
    let operand = |mut at: usize| {
        while name == "env"
            && words
                .get(at)
                .is_some_and(|word| word.contains('=') && !word.starts_with('-'))
        {
            at += 1;
        }
        at
    };
    let mut starts = Vec::new();
    let mut cut = false;
    let mut seen = std::collections::HashSet::new();
    let mut todo = vec![1];
    while let Some(i) = todo.pop() {
        if !seen.insert(i) {
            continue;
        }
        if starts.len() >= WRAPPED_MAX {
            cut = true;
            break;
        }
        let Some(word) = words.get(i) else {
            continue;
        };
        if word == "--" {
            // A lone `-` after env's `--` is still `-i`.
            let dash = name == "env" && words.get(i + 1).is_some_and(|next| next == "-");
            starts.push((Vec::new(), operand(i + 1 + usize::from(dash))));
            continue;
        }
        if !word.starts_with('-') || (word == "-" && name != "env") {
            starts.push((Vec::new(), operand(i)));
            continue;
        }
        for opt in option(&spec, word) {
            match opt {
                Opt::Flag => todo.push(i + 1),
                Opt::Value {
                    attached: Some(value),
                    split: true,
                } => starts.push((spliced(&value), i + 1)),
                Opt::Value {
                    attached: Some(_), ..
                } => todo.push(i + 1),
                Opt::Value { split: true, .. } => {
                    if let Some(value) = words.get(i + 1) {
                        starts.push((spliced(value), i + 2));
                    }
                }
                Opt::Value { .. } => todo.push(i + 2),
                Opt::Stops => {}
            }
        }
    }
    if name == "timeout" {
        for (_, at) in &mut starts {
            *at += 1;
        }
    }
    starts.retain(|(lead, at)| !lead.is_empty() || *at < words.len());
    (starts, cut)
}

/// A `VAR=value` word, as a shell reads an assignment before a command.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(var, _)| {
        var.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && var.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Deny above ask above allow.
fn strictness(decision: &Decision) -> u8 {
    match decision {
        Decision::Allow => 0,
        Decision::Ask(_) => 1,
        Decision::Deny(_) => 2,
    }
}

/// Whether any one file's list matches, each judged with its own `!`
/// exceptions.
fn any_level(levels: &[Vec<Rule>], tool: &str, input: &Value, cwd: &Path) -> bool {
    levels
        .iter()
        .any(|rules| matches_list(rules, tool, input, cwd))
}

fn matches_list(rules: &[Rule], tool: &str, input: &Value, cwd: &Path) -> bool {
    let mut hit = false;
    for rule in rules {
        if let Some(pattern) = rule.raw.strip_prefix('!') {
            if hit && rule_matches(&parse_rule(pattern), tool, input, cwd) {
                hit = false;
            }
            continue;
        }
        if rule_matches(rule, tool, input, cwd) {
            hit = true;
        }
    }
    hit
}

/// Whether one of `rules`' `!` exceptions matches the call, tested as
/// `matches_list` tests an exception.
fn excepts(rules: &[Rule], tool: &str, input: &Value, cwd: &Path) -> bool {
    rules
        .iter()
        .filter_map(|rule| rule.raw.strip_prefix('!'))
        .any(|pattern| rule_matches(&parse_rule(pattern), tool, input, cwd))
}

fn rule_matches(rule: &Rule, tool: &str, input: &Value, cwd: &Path) -> bool {
    if rule.tool.starts_with("mcp__") {
        return glob_literal(&rule.tool, tool);
    }
    // A command rule reads a monitor's command as a
    // command's, as Claude Code's Monitor takes Bash's rules.
    // A `Monitor(...)` rule reads the command the same way.
    if tool == crate::tools::monitor::NAME
        && matches!(
            canonical(&rule.tool),
            "run_command" | crate::tools::monitor::NAME
        )
    {
        return rule
            .specifier
            .as_ref()
            .is_none_or(|s| bash_matches(s, input));
    }
    if canonical(&rule.tool) != canonical(tool) {
        return false;
    }
    let Some(specifier) = &rule.specifier else {
        return true;
    };

    if canonical(tool) == "run_command" {
        return bash_matches(specifier, input);
    }
    // A specifier with a `key:value` shape is the generic `Tool(param:value)`
    // form (or `WebFetch(domain:...)`), even for a path tool: a path glob
    // never itself needs a colon in this grammar, so the colon is what tells
    // the two forms apart (`docs/omnix.md` 4.15).
    if let Some(value) = specifier.strip_prefix("domain:") {
        return domain_matches(value, input);
    }
    if let Some((key, value)) = specifier.split_once(':') {
        return input.get(key).and_then(Value::as_str) == Some(value);
    }
    match canonical(tool) {
        "read_file" | "apply_patch" | "grep_files" | "list_dir" => {
            path_matches(specifier, input, cwd)
        }
        // `Agent(reviewer)` names one subagent type; an untyped call is
        // `general-purpose`, as Claude Code reads it, so that rule holds.
        // No input at all is `Governed::specs` asking about the tool itself,
        // which a rule naming one type never hides.
        "spawn_agent" => {
            !input.is_null()
                && input
                    .get("subagent_type")
                    .and_then(Value::as_str)
                    .unwrap_or(super::agents::GENERAL_PURPOSE)
                    == specifier
        }
        _ => input.get("name").and_then(Value::as_str) == Some(specifier.as_str()),
    }
}

/// `mcp__server__tool` matches literally; `mcp__server__*` matches any tool
/// on that server, and so does a bare `mcp__server`, as Claude Code's
/// permissions doc reads it (`docs/omnix.md` 4.15); a
/// `deny: ["mcp__server"]` matches that server's tools.
/// The pattern's server and tool are cut to `[a-zA-Z0-9_-]` first, as the
/// exposed names are (`mcp__my.server__*` binds `mcp__my_server__x`); a server whose cut name holds `__` reads as server and
/// tool, so it is never a bare rule.
fn glob_literal(pattern: &str, subject: &str) -> bool {
    let normal = mcp_pattern(pattern);
    let pattern = normal.as_str();
    if let Some(prefix) = pattern.strip_suffix('*') {
        return subject.starts_with(prefix);
    }
    let whole_server = pattern
        .strip_prefix("mcp__")
        .is_some_and(|server| !server.is_empty() && !server.contains("__"));
    if whole_server {
        return subject
            .strip_prefix(pattern)
            .is_some_and(|rest| rest.starts_with("__") && rest.len() > 2);
    }
    pattern == subject
}

/// An MCP rule's name with its server and tool parts cut as exposed names
/// are (`conventions::mcp::sanitize`), a `*` kept.
fn mcp_pattern(pattern: &str) -> String {
    let Some(rest) = pattern.strip_prefix("mcp__") else {
        return pattern.to_string();
    };
    let cut = |part: &str| -> String {
        part.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '*') {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    match rest.split_once("__") {
        Some((server, tool)) => format!("mcp__{}__{}", cut(server), cut(tool)),
        None => format!("mcp__{}", cut(rest)),
    }
}

/// Bash prefix rules: `*` matches any text including spaces, and a trailing
/// `:*` is the same as a trailing ` *` (`docs/omnix.md` 4.15).
fn bash_matches(specifier: &str, input: &Value) -> bool {
    let command = input
        .get("command")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .or_else(|| {
            input
                .get("command")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();

    let normalized = if let Some(prefix) = specifier.strip_suffix(":*") {
        format!("{prefix} *")
    } else {
        specifier.to_string()
    };

    // A trailing ` *` also takes the bare command (`Bash(ls *)` matches
    // `ls`, never `lsof`), and `(?s)` lets `*` cross a newline inside a
    // quoted argument, so a multi line command never slips past a deny.
    let (body, bare_too) = match normalized.strip_suffix(" *") {
        Some(prefix) => (prefix.to_string(), true),
        None => (normalized, false),
    };
    let mut regex_str = String::from("(?s)^");
    for part in split_keep_stars(&body) {
        if part == "*" {
            regex_str.push_str(".*");
        } else {
            regex_str.push_str(&regex::escape(&part));
        }
    }
    if bare_too {
        regex_str.push_str("(?: .*)?");
    }
    regex_str.push('$');
    Regex::new(&regex_str)
        .map(|re| re.is_match(&command))
        .unwrap_or(false)
}

fn split_keep_stars(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    for c in s.chars() {
        if c == '*' {
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
            parts.push("*".to_string());
        } else {
            current.push(c);
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

/// Read/Edit path roots: `//` absolute, `~/` home, a bare `/` relative to
/// the settings root (here, `cwd`, since callers hand this crate one
/// project directory rather than a settings file path), `./` or bare
/// relative to `cwd`, `**` and `*` as globs (`docs/omnix.md` 4.15).
///
/// Built from plain forward-slash strings rather than `Path::join`:
/// `Path::join` treats a leading `/` as platform dependent (an absolute
/// replacement on Unix, merely root-of-current-drive on Windows), which
/// silently breaks the `//` and bare `/` roots this grammar defines as text,
/// not as a filesystem call.
fn path_matches(specifier: &str, input: &Value, cwd: &Path) -> bool {
    // Omnix's own tools name `path`; Claude Code's Read, Edit and Write,
    // judged through the claude_code bridge, name `file_path`.
    let Some(given) = input
        .get("path")
        .or_else(|| input.get("file_path"))
        .and_then(Value::as_str)
    else {
        return true;
    };
    let given = to_slash(given);
    let cwd_str = normalize_lexical(&to_slash(&cwd.to_string_lossy()));
    // Normalised the way `apply_patch` resolves a write (`.` dropped, `..`
    // popped), so `./secrets/x` or `src/../secrets/x` cannot slip past a
    // `secrets/**` rule that the file still lands under.
    let candidate = normalize_lexical(&if is_absolute_str(&given) {
        given
    } else {
        format!("{cwd_str}/{given}")
    });
    // Judged as written and where it lands (`landing`), so a short name
    // (`CREDEN~1/k.txt`) or a link is judged by the folder it writes into.
    path_matches_under(specifier, &candidate, &cwd_str)
        || path_matches_under(specifier, &landing(&candidate), &landing(&cwd_str))
}

/// `candidate` against `specifier`, its relative roots read under `cwd_str`.
fn path_matches_under(specifier: &str, candidate: &str, cwd_str: &str) -> bool {
    let pattern = if let Some(rest) = specifier.strip_prefix("//") {
        format!("/{rest}")
    } else if let Some(rest) = specifier.strip_prefix("~/") {
        format!("{}/{rest}", to_slash(&dirs_home().to_string_lossy()))
    } else if let Some(rest) = specifier.strip_prefix('/') {
        format!("{cwd_str}/{rest}")
    } else if let Some(rest) = specifier.strip_prefix("./") {
        format!("{cwd_str}/{rest}")
    } else {
        format!("{cwd_str}/{specifier}")
    };
    // The rule's side is normalised too, so a cwd with a trailing slash
    // reads the same on both.
    let pattern = normalize_lexical(&pattern);

    // NTFS and APFS's default volume ignore letter case, so `SECRETS/x`
    // lands in `secrets/`.
    if cfg!(any(windows, target_os = "macos")) {
        glob_matches(
            &pattern.to_lowercase(),
            Path::new(&candidate.to_lowercase()),
        )
    } else {
        glob_matches(&pattern, Path::new(candidate))
    }
}

/// An absolute, normalised forward-slash `path` where a write would land:
/// its deepest existing ancestor canonicalised, as `apply_patch`'s
/// `resolve_for_write` does, so a short name (`CREDEN~1`), a link or another
/// letter case reads as the real folder, with the part not yet there
/// appended. `path` itself when nothing of it resolves.
pub(crate) fn landing(path: &str) -> String {
    let given = Path::new(path);
    for existing in given.ancestors() {
        let Ok(real) = existing.canonicalize() else {
            continue;
        };
        let rest = given.strip_prefix(existing).unwrap_or(Path::new(""));
        let real = to_slash(&real.join(rest).to_string_lossy());
        // Windows canonicalises to a verbatim path (`\\?\C:\...`).
        let real = match real.strip_prefix("//?/UNC/") {
            Some(unc) => format!("//{unc}"),
            None => real.strip_prefix("//?/").unwrap_or(&real).to_string(),
        };
        return normalize_lexical(&real);
    }
    path.to_string()
}

/// An absolute forward-slash path with every `.` dropped and every `..`
/// popped, never above its root (`/` or a drive).
pub(crate) fn normalize_lexical(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for (i, seg) in path.split('/').enumerate() {
        match seg {
            "" if i > 0 => {}
            "." => {}
            ".." => {
                if out.len() > 1 {
                    out.pop();
                }
            }
            s => out.push(s),
        }
    }
    if out == [""] {
        "/".to_string()
    } else {
        out.join("/")
    }
}

pub(crate) fn to_slash(s: &str) -> String {
    s.replace('\\', "/")
}

pub(crate) fn is_absolute_str(s: &str) -> bool {
    s.starts_with('/') || s.get(1..2) == Some(":")
}

pub(crate) fn dirs_home() -> std::path::PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from)
        .unwrap_or_default()
}

fn domain_matches(pattern: &str, input: &Value) -> bool {
    let Some(url) = input.get("url").and_then(Value::as_str) else {
        return false;
    };
    let host = url
        .split("://")
        .last()
        .unwrap_or(url)
        .split('/')
        .next()
        .unwrap_or("");
    host == pattern || host.ends_with(&format!(".{pattern}"))
}

#[cfg(test)]
mod tests {

    use super::*;
    use serde_json::json;

    fn settings(allow: &[&str], ask: &[&str], deny: &[&str]) -> Rules {
        Rules::from_settings(&PermissionsSettings {
            default_mode: None,
            allow: allow.iter().map(|s| s.to_string()).collect(),
            ask: ask.iter().map(|s| s.to_string()).collect(),
            deny: deny.iter().map(|s| s.to_string()).collect(),
            additional_directories: vec![],
            ..Default::default()
        })
    }

    fn cwd() -> std::path::PathBuf {
        std::env::temp_dir()
    }

    /// A search of the session's own folder
    /// is a reader; one of every project asks, and dontAsk refuses it.
    #[test]
    fn a_search_of_every_project_asks_where_its_own_folder_reads() {
        let rules = settings(&[], &[], &[]);
        assert_eq!(
            rules.decide("session_search", &json!({"query": "x"}), &cwd()),
            Decision::Allow
        );
        assert!(matches!(
            rules.decide(
                "session_search",
                &json!({"query": "x", "project": "all"}),
                &cwd()
            ),
            Decision::Ask(_)
        ));
        let dont = Rules::from_settings(&PermissionsSettings {
            default_mode: Some("dontAsk".into()),
            ..Default::default()
        });
        assert!(matches!(
            dont.decide(
                "session_search",
                &json!({"query": "x", "project": "all"}),
                &cwd()
            ),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn a_bare_tool_rule_allows_every_call() {
        let rules = settings(&["Read"], &[], &[]);
        assert_eq!(
            rules.decide("read_file", &json!({"path": "a.txt"}), &cwd()),
            Decision::Allow
        );
    }

    #[test]
    fn the_omnix_and_claude_code_spellings_of_a_tool_are_interchangeable() {
        let rules = settings(&["Bash"], &[], &[]);
        assert_eq!(
            rules.decide("run_command", &json!({"command": ["ls"]}), &cwd()),
            Decision::Allow
        );
    }

    /// A command rule reads a monitor's command as a
    /// command's, a `monitor` rule names the monitor alone, and with no
    /// rule it is no reader: it asks, and plan mode refuses it.
    #[test]
    fn a_command_rule_judges_a_monitors_command() {
        let tail = json!({"command": ["tail", "-f", "app.log"], "description": "log"});
        let curl = json!({"command": ["curl", "https://x"], "description": "poll"});
        let rules = settings(&["Bash(tail *)"], &[], &["Bash(curl *)"]);
        assert_eq!(rules.decide("monitor", &tail, &cwd()), Decision::Allow);
        assert!(matches!(
            rules.decide("monitor", &curl, &cwd()),
            Decision::Deny(_)
        ));
        let named = settings(&["monitor"], &[], &[]);
        assert_eq!(named.decide("monitor", &curl, &cwd()), Decision::Allow);
        assert!(matches!(
            named.decide("run_command", &curl, &cwd()),
            Decision::Ask(_)
        ));
        let none = settings(&[], &[], &[]);
        assert!(matches!(
            none.decide("monitor", &tail, &cwd()),
            Decision::Ask(_)
        ));
        assert!(!is_reader(canonical("monitor")));
        assert!(matches!(
            none.with_mode("plan").decide("monitor", &tail, &cwd()),
            Decision::Deny(_)
        ));
    }

    /// A rule spelled `Monitor`, Claude Code's name, judges a
    /// monitor's command, and a bare stop never asks, in any mode.
    #[test]
    fn a_monitor_rule_and_a_stop_read_as_claude_codes() {
        let tail = json!({"command": ["tail", "-f", "app.log"], "description": "log"});
        let curl = json!({"command": ["curl", "https://x"], "description": "poll"});
        let rules = settings(&["Monitor(tail *)"], &[], &["Monitor(curl *)"]);
        assert_eq!(rules.decide("monitor", &tail, &cwd()), Decision::Allow);
        assert!(matches!(
            rules.decide("monitor", &curl, &cwd()),
            Decision::Deny(_)
        ));
        assert_eq!(claude_name("monitor"), "Monitor");
        let stop = json!({"stop": "mon-1"});
        for mode in ["default", "plan", "acceptEdits", "dontAsk", "auto"] {
            assert_eq!(
                settings(&[], &[], &[])
                    .with_mode(mode)
                    .decide("monitor", &stop, &cwd()),
                Decision::Allow,
                "{mode}"
            );
        }
        // No ask or deny rule touches a bare stop either.
        for mode in ["default", "dontAsk"] {
            let ruled = settings(&[], &["Bash", "monitor"], &["Monitor"]).with_mode(mode);
            assert_eq!(
                ruled.decide("monitor", &stop, &cwd()),
                Decision::Allow,
                "{mode}"
            );
        }
    }

    #[test]
    fn a_bash_star_matches_any_trailing_text_including_spaces() {
        let rules = settings(&["Bash(npm run *)"], &[], &[]);
        assert_eq!(
            rules.decide(
                "run_command",
                &json!({"command": ["npm", "run", "build", "--watch"]}),
                &cwd()
            ),
            Decision::Allow
        );
    }

    #[test]
    fn a_bash_rule_with_no_star_only_matches_that_exact_command() {
        let rules = settings(&["Bash(npm run build)"], &[], &[]);
        assert!(matches!(
            rules.decide(
                "run_command",
                &json!({"command": ["npm", "run", "build", "--watch"]}),
                &cwd()
            ),
            Decision::Ask(_)
        ));
    }

    #[test]
    fn a_trailing_colon_star_is_the_same_as_a_trailing_space_star() {
        let colon_star = settings(&["Bash(npm run:*)"], &[], &[]);
        let space_star = settings(&["Bash(npm run *)"], &[], &[]);
        let input = json!({"command": ["npm", "run", "test"]});
        assert_eq!(
            colon_star.decide("run_command", &input, &cwd()),
            space_star.decide("run_command", &input, &cwd())
        );
    }

    #[test]
    fn deny_wins_over_an_allow_for_the_same_call() {
        let rules = settings(&["Bash"], &[], &["Bash(rm *)"]);
        assert!(matches!(
            rules.decide(
                "run_command",
                &json!({"command": ["rm", "-rf", "x"]}),
                &cwd()
            ),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn ask_wins_over_allow_when_both_match() {
        let rules = settings(&["Bash"], &["Bash(npm *)"], &[]);
        assert!(matches!(
            rules.decide(
                "run_command",
                &json!({"command": ["npm", "install"]}),
                &cwd()
            ),
            Decision::Ask(_)
        ));
    }

    #[test]
    fn a_command_given_as_a_string_is_seen_as_the_argv_the_tool_runs() {
        // `run_command` splits a string `command` and runs it; every reader
        // of the call sees those words, never an empty command.
        let call = json!({"command": "rm -rf build"});
        let rules = settings(&[], &[], &["Bash(rm:*)"]);
        assert!(matches!(
            rules.decide("run_command", &call, &cwd()),
            Decision::Deny(_)
        ));
        let seen = claude_tool_inputs("run_command", &call, &cwd());
        assert_eq!(seen[0].1["command"], "rm -rf build");
        let argv = json!({"command": ["rm", "-rf", "build"]});
        assert_eq!(
            claude_tool_inputs("run_command", &argv, &cwd())[0].1["command"],
            "rm -rf build"
        );
    }

    /// The strings a split reads as `rm -rf build`, so
    /// `run_command` and `monitor` run `rm` for each.
    const BYPASS: [&str; 6] = [
        "\"rm\" -rf build",
        "'rm' -rf build",
        "r''m -rf build",
        "  rm -rf build",
        "rm\t-rf build",
        "rm  -rf build",
    ];

    const COMMAND_TOOLS: [&str; 2] = ["run_command", "monitor"];

    /// A call of `tool` running the string `line`.
    fn string_call(tool: &str, line: &str) -> Value {
        match tool {
            "monitor" => json!({"command": line, "description": "d"}),
            _ => json!({"command": line}),
        }
    }

    fn rules_in(mode: &str, allow: &[&str], ask: &[&str], deny: &[&str]) -> Rules {
        let mut rules = settings(allow, ask, deny);
        if mode == "refused" {
            rules.refused = true;
        } else {
            rules.default_mode = mode.to_string();
        }
        rules
    }

    #[test]
    fn the_six_bypass_strings_are_judged_by_the_rm_they_run() {
        for tool in COMMAND_TOOLS {
            for line in BYPASS {
                let call = string_call(tool, line);
                assert_eq!(
                    crate::tools::run_command::argv(&call).unwrap(),
                    ["rm", "-rf", "build"],
                    "{line:?}"
                );
                for (allow, ask, deny, want) in [
                    (&[][..], &[][..], &["Bash(rm:*)"][..], "deny"),
                    (&["Bash"][..], &[][..], &["Bash(rm:*)"][..], "deny"),
                    (&["Bash"][..], &["Bash(rm:*)"][..], &[][..], "ask"),
                ] {
                    let got = settings(allow, ask, deny).decide(tool, &call, &cwd());
                    let ok = match want {
                        "deny" => matches!(got, Decision::Deny(_)),
                        _ => matches!(got, Decision::Ask(_)),
                    };
                    assert!(ok, "{tool} {line:?} {allow:?} {ask:?} {deny:?}: {got:?}");
                }
            }
            let monitor = settings(&[], &[], &["Monitor(rm:*)"]);
            for line in BYPASS {
                assert!(matches!(
                    monitor.decide("monitor", &string_call("monitor", line), &cwd()),
                    Decision::Deny(_)
                ));
            }
        }
    }

    /// A deny rule written against a string's own spelling still denies it.
    #[test]
    fn a_deny_rule_still_denies_its_own_quoted_spelling() {
        for (rule, line) in [
            ("Bash(rm -rf 'my dir')", "rm -rf 'my dir'"),
            ("Bash(rm -rf \"build\")", "rm -rf \"build\""),
            ("Bash(git commit -m \"x\")", "git commit -m \"x\""),
            ("Bash(echo a  b)", "echo a  b"),
        ] {
            for tool in COMMAND_TOOLS {
                let got =
                    settings(&[], &[], &[rule]).decide(tool, &string_call(tool, line), &cwd());
                assert!(matches!(got, Decision::Deny(_)), "{tool} {rule} {line:?}");
            }
        }
    }

    /// An allow rule allows a string only where it allows both the raw text
    /// and the words: the joined words lose their boundaries.
    #[test]
    fn an_allow_rule_never_allows_more_than_its_raw_text_and_its_words() {
        let not_allowed = [
            (
                "Bash(bash -c echo *)",
                "bash -c \"echo hi; git push --force\"",
            ),
            ("Bash(rm -rf my dir)", "rm -rf 'my dir'"),
            // The costs: a quoted program, and a literal quoted command.
            ("Bash(git:*)", "\"git\" status"),
            ("Bash(git commit -m \"x\")", "git commit -m \"x\""),
        ];
        for tool in COMMAND_TOOLS {
            for (rule, line) in not_allowed {
                let got =
                    settings(&[rule], &[], &[]).decide(tool, &string_call(tool, line), &cwd());
                assert!(
                    matches!(got, Decision::Ask(_)),
                    "{tool} {rule} {line:?}: {got:?}"
                );
            }
            let got = settings(&["Bash(git status)"], &[], &[]).decide(
                tool,
                &string_call(tool, "git status"),
                &cwd(),
            );
            assert_eq!(got, Decision::Allow);
        }
    }

    /// An allow list's `!` takes a string back where either spelling of
    /// it, the raw text or the words, names it.
    #[test]
    fn an_allow_lists_exception_takes_back_every_spelling() {
        let cases = [
            (["Bash(git:*)", "!Bash(git push *)"], "git \"push\" --force"),
            (["Bash(git:*)", "!Bash(git push *)"], "git  push --force"),
            (["Bash(*)", "!Bash(rm:*)"], "'rm' -rf build"),
            (["Bash(*)", "!Bash(rm -rf 'my dir')"], "rm -rf 'my dir'"),
        ];
        for tool in COMMAND_TOOLS {
            for (list, line) in cases {
                let got = settings(&list, &[], &[]).decide(tool, &string_call(tool, line), &cwd());
                assert!(
                    matches!(got, Decision::Ask(_)),
                    "{tool} {list:?} {line:?}: {got:?}"
                );
            }
        }
    }

    /// A deny list's `!` frees a string only where neither reading is
    /// denied: spellings that run `git status` and nothing else.
    #[test]
    fn a_deny_lists_exception_frees_only_what_runs_the_exempted_command() {
        let rules = settings(&[], &[], &["Bash(git:*)", "!Bash(git status)"]);
        for tool in COMMAND_TOOLS {
            for line in ["git status", "\"git\" status", "'git' status"] {
                let got = rules.decide(tool, &string_call(tool, line), &cwd());
                assert!(matches!(got, Decision::Ask(_)), "{tool} {line:?}: {got:?}");
            }
            for line in [
                "git status; rm x",
                "git 'status' --porcelain",
                "git status\nrm x",
                "git status \"\" x",
                // Runs `git status`, but its raw text is denied.
                "git  status",
            ] {
                let got = rules.decide(tool, &string_call(tool, line), &cwd());
                assert!(matches!(got, Decision::Deny(_)), "{tool} {line:?}: {got:?}");
            }
        }
    }

    /// `deny_rule` and `asks` judge a string as `decide` does: a deny or
    /// an ask rule the words alone meet is the rule's own.
    #[test]
    fn deny_rule_and_asks_read_a_string_as_decide_does() {
        let deny = settings(&["Bash"], &[], &["Bash(rm:*)"]);
        let ask = settings(&["Bash"], &["Bash(rm:*)"], &[]);
        for tool in COMMAND_TOOLS {
            for line in BYPASS {
                let call = string_call(tool, line);
                assert!(deny.deny_rule(tool, &call, &cwd()), "{tool} {line:?}");
                assert!(ask.asks(tool, &call, &cwd()), "{tool} {line:?}");
            }
        }
    }

    /// Ask rules met by a string's raw text alone: the words reading lands
    /// on the mode's own ask, a tie the words win in `judged`.
    const RAW_ONLY_ASKS: [(&str, &str); 4] = [
        ("Bash(rm -rf 'my dir')", "rm -rf 'my dir'"),
        ("Bash(echo a  b)", "echo a  b"),
        ("Bash(git commit -m \"x\")", "git commit -m \"x\""),
        ("Bash(rm -rf \"build\")", "rm -rf \"build\""),
    ];

    /// `asks` and `deny_rule` hold when either reading's rule does: an ask
    /// or a deny rule met by the raw text alone keeps its own force.
    #[test]
    fn asks_and_deny_rule_hold_for_a_rule_on_the_raw_text_alone() {
        for tool in COMMAND_TOOLS {
            for mode in ["default", "acceptEdits", "auto", "refused"] {
                for (rule, line) in RAW_ONLY_ASKS {
                    let rules = rules_in(mode, &[], &[rule], &[]);
                    let call = string_call(tool, line);
                    assert!(rules.asks(tool, &call, &cwd()), "{tool} {mode} {rule}");
                }
            }
            let deny = settings(&[], &[], &["Bash(\"rm\" *)"]);
            let call = string_call(tool, "\"rm\" -rf build");
            assert!(deny.deny_rule(tool, &call, &cwd()), "{tool}");
        }
    }

    /// Through the own loop's gate (`Governed::call`), an ask rule met by
    /// the raw text alone parks the call forced, so neither
    /// auto's classifier nor an earlier allow for the run skips the prompt.
    #[test]
    fn a_raw_text_ask_rule_parks_the_call_forced() {
        use crate::conventions::hooks::{HooksConfig, Runner};
        use crate::model::{ToolHandler, ToolOutcome, take_parked};
        let dir = tempfile::tempdir().unwrap();
        for mode in ["default", "auto"] {
            for (rule, line) in RAW_ONLY_ASKS {
                let governed = super::super::Governed::new(
                    crate::tools::LocalTools::new(dir.path()),
                    rules_in(mode, &[], &[rule], &[]),
                    Runner::new(HooksConfig::new(), dir.path(), "s"),
                    dir.path(),
                );
                for tool in COMMAND_TOOLS {
                    let out = governed.call(tool, &string_call(tool, line));
                    assert!(matches!(out, ToolOutcome::Proposed(_)), "{out:?}");
                    let parked = take_parked().unwrap();
                    assert!(parked.forced, "{mode} {tool} {rule}");
                }
            }
        }
    }

    /// Plan mode refuses what no rule allows; an ask rule meeting only the
    /// words never turns that refusal into a prompt.
    #[test]
    fn plan_mode_still_refuses_a_string_an_ask_rule_reads_by_its_words() {
        let rules = rules_in("plan", &[], &["Bash(rm *)"], &[]);
        for tool in COMMAND_TOOLS {
            let got = rules.decide(tool, &string_call(tool, "\"rm\" -rf build"), &cwd());
            assert!(matches!(got, Decision::Deny(_)), "{tool}: {got:?}");
        }
    }

    /// The baseline, the reading from before wrapped programs were judged,
    /// kept apart from the code: a string is decided as its raw text and as
    /// its words, the stricter standing; an array once.
    fn base_decide(rules: &Rules, tool: &str, input: &Value) -> Decision {
        let raw = rules.decide_as_given(tool, input, &cwd());
        match words_reading(tool, input) {
            Some(words) => {
                let by_words = rules.decide_as_given(tool, &words, &cwd());
                if strictness(&by_words) >= strictness(&raw) {
                    by_words
                } else {
                    raw
                }
            }
            None => raw,
        }
    }

    /// The baseline's `deny_rule` and `asks`.
    fn base_deny_rule(rules: &Rules, tool: &str, input: &Value) -> bool {
        rules.names(&rules.deny, tool, input, &cwd())
            || words_reading(tool, input)
                .is_some_and(|w| rules.names(&rules.deny, tool, &w, &cwd()))
    }

    fn base_asks(rules: &Rules, tool: &str, input: &Value) -> bool {
        rules.asks_as_given(tool, input, &cwd())
            || words_reading(tool, input).is_some_and(|w| rules.asks_as_given(tool, &w, &cwd()))
    }

    /// `line` as a call of `tool`, as a string and as the array of its words.
    fn both_forms(tool: &str, line: &str) -> [Value; 2] {
        let string = string_call(tool, line);
        let mut array = string.clone();
        array["command"] = crate::tools::run_command::argv(&string).unwrap().into();
        [string, array]
    }

    /// Lines that run `rm` through a wrapper, a shell's
    /// script flag or another spelling of the program.
    const WRAPPED: [&str; 45] = [
        "env rm -rf x",
        "env -i -u HOME -- rm -rf x",
        "env -S 'rm -rf x'",
        "FOO=1 rm -rf x",
        "FOO=1 BAR=2 rm -rf x",
        "sudo rm -rf x",
        "sudo -u root -E -n -- rm -rf x",
        "doas rm -rf x",
        "doas -u root rm -rf x",
        "nice rm -rf x",
        "nice -n 10 rm -rf x",
        "nice -5 rm -rf x",
        "timeout 5 rm -rf x",
        "timeout -s KILL -k 1 5s rm -rf x",
        "nohup rm -rf x",
        "command rm -rf x",
        "command -p rm -rf x",
        "busybox rm -rf x",
        "stdbuf -oL rm -rf x",
        "stdbuf -o L rm -rf x",
        "time rm -rf x",
        "xargs rm -rf",
        "xargs -0 -n 1 rm -rf",
        "sh -c 'rm -rf x'",
        "bash -c 'rm -rf x'",
        "bash -lc 'rm -rf x'",
        "bash -l -e -c 'rm -rf x'",
        "zsh -c 'rm -rf x'",
        "dash -c 'rm -rf x'",
        "ksh -c 'rm -rf x'",
        "cmd /c rm -rf x",
        "cmd /C \"rm -rf x\"",
        "cmd.exe /s /c rm -rf x",
        "powershell -c 'rm -rf x'",
        "powershell -Command 'rm -rf x'",
        "pwsh -NoProfile -Command rm -rf x",
        "/bin/rm -rf x",
        "C:\\tools\\rm.exe -rf x",
        "rm.exe -rf x",
        "rm.cmd -rf x",
        "rm.bat -rf x",
        "sudo env FOO=1 /bin/rm -rf x",
        "bash -c \"sudo rm -rf x\"",
        "sh -c \"sh -c 'rm -rf x'\"",
        "nohup bash -c 'timeout 5 rm -rf x'",
    ];

    /// Every wrapped line, string and array, both tools: a deny rule on the
    /// program refuses it as the rule's own, an ask rule forces the prompt.
    fn assert_runs_rm(lines: &[&str]) {
        let deny = settings(&[], &[], &["Bash(rm:*)"]);
        let ask = settings(&["Bash"], &["Bash(rm:*)"], &[]);
        let mut missed = Vec::new();
        for line in lines {
            for tool in COMMAND_TOOLS {
                for (form, call) in ["string", "array"].iter().zip(both_forms(tool, line)) {
                    let denied = deny.decide(tool, &call, &cwd());
                    let asked = ask.decide(tool, &call, &cwd());
                    if !matches!(denied, Decision::Deny(_))
                        || !deny.deny_rule(tool, &call, &cwd())
                        || !matches!(asked, Decision::Ask(_))
                        || !ask.asks(tool, &call, &cwd())
                    {
                        missed.push(format!("{tool} {form} {line:?}: {denied:?} {asked:?}"));
                    }
                }
            }
        }
        assert!(missed.is_empty(), "{} missed: {missed:#?}", missed.len());
    }

    #[test]
    fn a_program_rule_holds_through_every_wrapper_and_spelling() {
        assert_runs_rm(&WRAPPED);
    }

    /// Windows finds `RM` as `rm`; elsewhere `RM` is another program.
    #[cfg(windows)]
    #[test]
    fn a_programs_case_is_folded_on_windows() {
        assert_runs_rm(&["RM -rf x", "Rm.EXE -rf x", "C:\\Tools\\RM.exe -rf x"]);
    }

    #[cfg(not(windows))]
    #[test]
    fn a_programs_case_is_kept_off_windows() {
        let deny = settings(&[], &[], &["Bash(rm:*)"]);
        for tool in COMMAND_TOOLS {
            for call in both_forms(tool, "RM -rf x") {
                let got = deny.decide(tool, &call, &cwd());
                assert!(matches!(got, Decision::Ask(_)), "{tool} {call}: {got:?}");
                assert!(!deny.deny_rule(tool, &call, &cwd()), "{tool} {call}");
            }
        }
    }

    /// Lines that name `rm` without running it, or wrap nothing, decide as
    /// the baseline does; an allow rule on the program or on the wrapper
    /// keeps the baseline's answer.
    #[test]
    fn a_line_that_runs_no_wrapped_program_decides_as_the_baseline() {
        let lists: [(&[&str], &[&str], &[&str]); 2] = [
            (&[], &[], &["Bash(rm:*)"]),
            (&["Bash"], &["Bash(rm:*)"], &[]),
        ];
        for line in [
            "echo rm",
            "git commit -m \"rm x\"",
            "env",
            "command -v rm",
            "timeout 5",
            "grep rm file",
        ] {
            for (allow, ask, deny) in lists {
                let rules = settings(allow, ask, deny);
                for tool in COMMAND_TOOLS {
                    for call in both_forms(tool, line) {
                        assert_eq!(
                            rules.decide(tool, &call, &cwd()),
                            base_decide(&rules, tool, &call),
                            "{tool} {call}"
                        );
                        assert_eq!(
                            rules.deny_rule(tool, &call, &cwd()),
                            base_deny_rule(&rules, tool, &call),
                            "{tool} {call}"
                        );
                        assert_eq!(
                            rules.asks(tool, &call, &cwd()),
                            base_asks(&rules, tool, &call),
                            "{tool} {call}"
                        );
                    }
                }
            }
        }
        for tool in COMMAND_TOOLS {
            for call in both_forms(tool, "git status") {
                let got = settings(&["Bash(git:*)"], &[], &[]).decide(tool, &call, &cwd());
                assert_eq!(got, Decision::Allow, "{tool} {call}");
            }
            let rules = settings(&["Bash(env:*)"], &[], &["Bash(rm:*)"]);
            for call in both_forms(tool, "env rm -rf x") {
                let got = rules.decide(tool, &call, &cwd());
                assert!(matches!(got, Decision::Deny(_)), "{tool} {call}: {got:?}");
            }
            let rules = settings(&["Bash(sudo:*)"], &["Bash(rm:*)"], &[]);
            for call in both_forms(tool, "sudo rm x") {
                let got = rules.decide(tool, &call, &cwd());
                assert!(matches!(got, Decision::Ask(_)), "{tool} {call}: {got:?}");
                assert!(rules.asks(tool, &call, &cwd()), "{tool} {call}");
            }
        }
    }

    /// Option spellings getopt reads as running the
    /// program: short clusters ending in a letter that takes a value, an
    /// attached value, `env -S` and `--opt=value` (no extra word), an
    /// unambiguous long prefix, and a shell's options after `-c`.
    const SPELLED: [&str; 50] = [
        "env -iu A rm x",
        "env -iC /tmp rm x",
        "sudo -iu root rm x",
        "sudo -nu root rm x",
        "sudo -Eu root rm x",
        "xargs -0n 1 rm",
        "xargs -rn 1 rm",
        "time -ao f rm x",
        "env -uA rm x",
        "sudo -uroot rm x",
        "nice -n1 rm x",
        "time -ofile rm x",
        "xargs -n1 rm",
        "env -S'rm x'",
        "env \"--split-string=rm x\"",
        "env --unset=A rm x",
        "env --chdir=/tmp rm x",
        "sudo --user=root rm x",
        "sudo --group=g rm x",
        "sudo --close-from=3 rm x",
        "sudo --chdir=/ rm x",
        "sudo --host=h rm x",
        "sudo --prompt=p rm x",
        "sudo --role=r rm x",
        "sudo --type=t rm x",
        "sudo --other-user=u rm x",
        "sudo --command-timeout=5 rm x",
        "sudo --chroot=/ rm x",
        "nice --adjustment=5 rm x",
        "timeout --signal=KILL 5 rm x",
        "timeout --kill-after=1 5 rm x",
        "stdbuf --input=L rm x",
        "stdbuf --output=L rm x",
        "stdbuf --error=L rm x",
        "time --format=f rm x",
        "time --output=f rm x",
        "xargs --arg-file=f rm",
        "xargs --delimiter=, rm",
        "xargs --max-args=1 rm",
        "xargs --max-procs=2 rm",
        "xargs --max-chars=9 rm",
        "xargs --process-slot-var=V rm",
        "env --uns A rm x",
        "nice --adj 5 rm x",
        "timeout --sig KILL 5 rm x",
        "timeout --kill 1 5 rm x",
        "stdbuf --out L rm x",
        "time --out f rm x",
        "xargs --max-a 1 rm",
        "bash -c -e 'rm x'",
    ];

    #[test]
    fn a_program_rule_holds_through_every_option_spelling() {
        assert_runs_rm(&SPELLED);
        assert_runs_rm(&["bash -c -- 'rm x'"]);
        for (line, words) in [
            ("env -S'rm x'", ["env", "-Srm x"]),
            (
                "env \"--split-string=rm x\"",
                ["env", "--split-string=rm x"],
            ),
        ] {
            assert_eq!(
                crate::tools::run_command::argv(&json!({"command": line})).unwrap(),
                words
            );
        }
        assert_eq!(
            crate::tools::run_command::argv(&json!({"command": "bash -c -e 'rm x'"})).unwrap(),
            ["bash", "-c", "-e", "rm x"]
        );
    }

    /// `env -S`'s words read again as env's own (options,
    /// `--`, assignments, a second `-S` among the program's arguments, `\_`
    /// as a space); a shell's options taking a value and `+` options before
    /// or after `-c`; table gaps (`env -a`, `--argv0`, `-P`, xargs' optional
    /// letters and BSD `-J`, `-R`, `-S`, `sudo -a`, `-c`, `-h`, `doas -a`).
    const ROUND_FIVE: [&str; 39] = [
        "env -S'-i rm x'",
        "env -S'-u FOO rm x'",
        "env -S'-- rm x'",
        "env -S -S'rm x'",
        "env -S'FOO=1 rm x'",
        "env -S 'rm x' -S ls",
        "env -S rm -S ls",
        "env -S'rm\\_x'",
        "bash -c -o errexit 'rm x'",
        "bash -c -O extglob 'rm x'",
        "bash -c +e 'rm x'",
        "bash -c +x 'rm x'",
        "bash -c +o errexit 'rm x'",
        "dash -c -o errexit 'rm x'",
        "sh -c -o noglob 'rm x'",
        "bash -xc -o errexit 'rm x'",
        "bash -o errexit -c 'rm x'",
        "bash --rcfile f -c 'rm x'",
        "bash --init-file f -c 'rm x'",
        "bash -c -o 'rm x'",
        "env -a foo rm x",
        "env -afoo rm x",
        "env --argv0 foo rm x",
        "env --argv0=foo rm x",
        "env -P /bin rm x",
        "xargs -iI rm",
        "xargs -eP rm",
        "xargs -eE rm",
        "xargs -J % rm",
        "xargs -R 1 rm",
        "xargs -S 255 rm",
        "sudo -a type rm x",
        "sudo -c class rm x",
        "sudo -h rm x",
        "sudo -hhost rm x",
        "doas -a style rm x",
        "sudo -i -h rm x",
        "xargs -i rm",
        "xargs -I {} rm",
    ];

    #[test]
    fn a_program_rule_holds_through_env_s_shell_options_and_the_table_gaps() {
        assert_runs_rm(&ROUND_FIVE);
        for (line, words) in [
            ("env -S'rm\\_x'", &["env", "-Srm\\_x"][..]),
            (
                "bash -c -o errexit 'rm x'",
                &["bash", "-c", "-o", "errexit", "rm x"],
            ),
            ("bash -c +e 'rm x'", &["bash", "-c", "+e", "rm x"]),
        ] {
            assert_eq!(
                crate::tools::run_command::argv(&json!({"command": line})).unwrap(),
                words
            );
        }
    }

    /// A value an option takes is never the program: these run `ls`, and
    /// are decided as `ls` under a deny and an ask rule on `rm`.
    #[test]
    fn an_options_value_named_rm_runs_nothing() {
        for line in [
            "env -u rm ls",
            "env --unset rm ls",
            "env --unset=rm ls",
            "env --uns rm ls",
            "timeout --sig rm 5 ls",
            "env -S'-u rm ls'",
            "env -urm ls",
            "timeout --signal rm 5 ls",
            "timeout -s rm 5 ls",
            "xargs -I rm ls",
            "nice -n rm",
            "sudo -u rm ls",
            "time -o rm ls",
        ] {
            basert_as_main(&settings(&[], &[], &["Bash(rm:*)"]), line, "deny");
            basert_as_main(&settings(&["Bash"], &["Bash(rm:*)"], &[]), line, "ask");
        }
    }

    /// The deliberate false denial: a long option no single known one
    /// matches is read both as a flag alone and as taking the next word.
    #[test]
    fn an_unknown_long_option_is_read_both_ways() {
        let deny = settings(&[], &[], &["Bash(rm:*)"]);
        assert_denied(&deny, "sudo --frobnicate rm ls");
        assert_denied(&deny, "sudo --frobnicate x rm ls");
        assert_denied(&deny, "xargs --max 1 rm");
    }

    /// `env` and `FOO=1` written `n` times before `rm x`.
    fn repeated(word: &str, n: usize) -> String {
        format!("{}rm x", format!("{word} ").repeat(n))
    }

    /// A command gives at most `WRAPPED_MAX` readings, so
    /// `decide` stays fast on a long one; the times print with
    /// `--nocapture`.
    #[test]
    fn a_long_command_is_decided_quickly_on_at_most_the_cap() {
        let deny = settings(&[], &[], &["Bash(rm:*)"]);
        let wrappers = repeated("env", 5000);
        let shell = json!({"command": [
            "sh",
            "-c",
            format!("{wrappers} sh -c \"{wrappers} sh -c '{wrappers}'\""),
        ]});
        let plain = "ab ".repeat(350_000);
        let cases = [
            ("env x 10000", json!({"command": repeated("env", 10_000)})),
            (
                "FOO=1 x 10000",
                json!({"command": repeated("FOO=1", 10_000)}),
            ),
            (
                "sudo env nice x 2000",
                json!({"command": repeated("sudo env nice", 2000)}),
            ),
            ("1 MB of words", json!({"command": plain})),
            ("3 shells of 5000 wrappers", shell),
        ];
        for (what, string) in cases {
            for tool in COMMAND_TOOLS {
                let mut array = string.clone();
                array["command"] = crate::tools::run_command::argv(&string).unwrap().into();
                for (form, call) in [("string", &string), ("array", &array)] {
                    let start = std::time::Instant::now();
                    let got = deny.decide(tool, call, &cwd());
                    let took = start.elapsed();
                    eprintln!("{what} {tool} {form}: {took:?} {got:?}");
                    assert!(took < std::time::Duration::from_secs(2), "{what}: {took:?}");
                    let found = wrapped_readings(tool, call).0.len();
                    assert!(found <= WRAPPED_MAX, "{what}: {found} readings");
                }
            }
        }
    }

    /// `word` written `n` times before `ls`.
    fn repeated_ls(word: &str, n: usize) -> String {
        format!("{}ls", format!("{word} ").repeat(n))
    }

    /// Both sides of the cap, in literal counts so a cap of 63 or 65 fails:
    /// 64 `env` before `rm x` denies by its reading `rm x`; before `ls`, 63
    /// and 64 read to the end and decide by their reading, 65 cut the readings
    /// and fail closed.
    #[test]
    fn the_cap_reads_sixty_four_wrappers_and_no_more() {
        let deny = settings(&[], &[], &["Bash(rm:*)"]);
        assert_denied(&deny, &repeated("env", 64));
        basert_as_main(&deny, &repeated_ls("env", 63), "63");
        basert_as_main(&deny, &repeated_ls("env", 64), "64");
        for tool in COMMAND_TOOLS {
            for call in both_forms(tool, &repeated_ls("env", 64)) {
                assert_eq!(wrapped_readings(tool, &call).0.len(), 64);
                assert!(!wrapped_readings(tool, &call).1, "{tool} {call}");
            }
        }
        assert_too_deep(&deny, &repeated_ls("env", 65));
    }

    /// Denied as too deeply wrapped to check, `deny_rule` true.
    fn assert_too_deep(rules: &Rules, line: &str) {
        for tool in COMMAND_TOOLS {
            for call in both_forms(tool, line) {
                assert_eq!(
                    rules.decide(tool, &call, &cwd()),
                    Decision::Deny(format!(
                        "`{tool}` is wrapped too deeply to check against the deny rules"
                    )),
                    "{tool} {call}"
                );
                assert!(rules.deny_rule(tool, &call, &cwd()), "{tool} {call}");
            }
        }
    }

    /// Commands that reach a bound with more to read fail
    /// closed under any deny rule for commands, ask under an ask rule, and
    /// decide by their readings with only allow rules or none.
    #[test]
    fn a_command_past_a_bound_fails_closed_under_a_command_rule() {
        let five = format!("/bin/env -S '{}' rm x", "/bin/env ".repeat(32).trim_end());
        let shells = "sh -c \"sh -c 'sh -c rm'\"";
        assert_eq!(
            crate::tools::run_command::argv(&json!({"command": &five}))
                .unwrap()
                .len(),
            5
        );
        let lines = [five, repeated("env", 65), repeated("/bin/env", 33)];
        let four = json!({"command": ["sh", "-c", shells]});
        let deny_rm = settings(&[], &[], &["Bash(rm:*)"]);
        let deny_curl = settings(&[], &[], &["Bash(curl:*)"]);
        let ask = settings(&["Bash"], &["Bash(rm:*)"], &[]);
        for line in &lines {
            assert_denied(&deny_rm, line);
            assert_too_deep(&deny_curl, line);
            assert_asks(&ask, line);
            for rules in [
                settings(&["Bash(env:*)"], &[], &[]),
                settings(&[], &[], &[]),
            ] {
                basert_as_main(&rules, line, "allow only");
            }
        }
        for tool in COMMAND_TOOLS {
            assert!(wrapped_readings(tool, &four).1, "{tool}");
            for rules in [&deny_rm, &deny_curl] {
                let got = rules.decide(tool, &four, &cwd());
                assert!(matches!(got, Decision::Deny(_)), "{tool}: {got:?}");
                assert!(rules.deny_rule(tool, &four, &cwd()));
            }
            assert!(matches!(ask.decide(tool, &four, &cwd()), Decision::Ask(_)));
            assert!(ask.asks(tool, &four, &cwd()));
            let none = settings(&["Bash(sh:*)"], &[], &[]);
            assert_eq!(
                none.decide(tool, &four, &cwd()),
                base_decide(&none, tool, &four)
            );
        }
    }

    /// Asks with `asks` true, an allow rule taken back.
    fn assert_asks(rules: &Rules, line: &str) {
        for tool in COMMAND_TOOLS {
            for call in both_forms(tool, line) {
                let got = rules.decide(tool, &call, &cwd());
                assert!(matches!(got, Decision::Ask(_)), "{tool} {call}: {got:?}");
                assert!(rules.asks(tool, &call, &cwd()), "{tool} {call}");
            }
        }
    }

    /// `n` assignments, `V0=x V1=x ...`, each followed by a space.
    fn assignments(n: usize) -> String {
        (0..n).map(|i| format!("V{i}=x ")).collect()
    }

    /// A run of assignments is one step, so a command that
    /// wraps nothing is never cut however many it sets, and decides as the
    /// baseline does; assignments before a denied program still deny it.
    #[test]
    fn a_run_of_assignments_is_one_step() {
        let lists = [
            settings(&[], &[], &["Bash(rm:*)"]),
            settings(&["Bash(*)"], &[], &["Bash(rm:*)"]),
        ];
        for n in [64, 65, 500] {
            for line in [
                format!("{}make", assignments(n)),
                format!("env {}make", assignments(n)),
            ] {
                for rules in &lists {
                    basert_as_main(rules, &line, &format!("{n}"));
                }
                for tool in COMMAND_TOOLS {
                    for call in both_forms(tool, &line) {
                        let (found, cut) = wrapped_readings(tool, &call);
                        assert!(!cut && found.len() <= 2, "{n} {tool}: {}", found.len());
                    }
                }
            }
        }
        let many = format!("{}rm x", assignments(500));
        assert_runs_rm(&["FOO=1 rm x", "env A=1 B=2 rm x", many.as_str()]);
        // Env's operands are assignments whenever they
        // hold `=`; a shell's prefix stays identifiers only.
        let odd = format!("env {}make", "1A=x a.b=1 =x A+=1 ".repeat(125));
        assert_runs_rm(&[
            "env 1A=x rm x",
            "env a.b=1 rm x",
            "env =x rm x",
            "env A+=1 rm x",
            "env -- 1A=x rm x",
        ]);
        for rules in &lists {
            basert_as_main(rules, &odd, "500 odd assignments");
            basert_as_main(rules, "1A=x rm x", "a shell's prefix");
        }
        for tool in COMMAND_TOOLS {
            for call in both_forms(tool, &odd) {
                let (found, cut) = wrapped_readings(tool, &call);
                assert!(!cut && found.len() <= 2, "{tool}: {}", found.len());
            }
        }
    }

    /// Options cut at the cap mark the readings cut, so the
    /// command fails closed: an option sudo did not know, read both ways,
    /// spent the 64 starts and `rm` was never read. `--set-home` and kin
    /// are in sudo's table now.
    #[test]
    fn options_cut_at_the_cap_fail_closed() {
        let rules = settings(&["Bash(*)"], &[], &["Bash(rm:*)"]);
        let known = format!(
            "sudo --set-home bash -c 'rm -rf x'{}",
            " --set-home aK".repeat(64)
        );
        assert_denied(&rules, &known);
        let unknown = format!("sudo --frob bash -c 'rm -rf x'{}", " --frob aK".repeat(64));
        assert_denied(&rules, &unknown);
        let script = format!("bash -c{} 'rm x'", " -o x".repeat(70));
        for tool in COMMAND_TOOLS {
            for line in [&unknown, &script] {
                for call in both_forms(tool, line) {
                    assert!(wrapped_readings(tool, &call).1, "{tool} {call}");
                }
            }
        }
        assert_denied(&rules, &script);
        assert_runs_rm(&[
            "sudo --no-update rm x",
            "sudo --login-class c rm x",
            "sudo --login-class=c rm x",
        ]);
        // A known option, so not read both ways: `ls` runs.
        let deny = settings(&[], &[], &["Bash(rm:*)"]);
        for line in [
            "sudo --set-home ls rm",
            "sudo --no-update ls rm",
            "sudo --login-class rm ls",
        ] {
            basert_as_main(&deny, line, "sudo table");
        }
    }

    /// A lone `-` after env is `-i`, and after a shell's
    /// `-c` it ends the options as `--` does.
    #[test]
    fn a_lone_dash_is_an_option_for_env_and_a_shell() {
        assert_runs_rm(&[
            "env - rm x",
            "env -i - rm x",
            "env -S'-' rm x",
            "env -S'- rm x'",
            "env -- - rm x",
            "env -i -- - rm x",
            "env -S\"-- -\" rm x",
            "bash -c - 'rm x'",
            "sh -c - 'rm x'",
            "dash -c - 'rm x'",
        ]);
    }

    /// Fail closed reads only a live list holding a rule for commands: a
    /// list of `!` exceptions alone binds nothing, and a list whose own
    /// exception matches the command as written is off.
    #[test]
    fn fail_closed_needs_a_live_rule_for_commands() {
        let line = repeated_ls("env", 65);
        for (what, rules) in [
            ("exceptions only", settings(&[], &[], &["!Bash(foo)"])),
            (
                "exceptions only, ask",
                settings(&["Bash"], &["!Bash(foo)"], &[]),
            ),
            (
                "own exception",
                settings(&[], &[], &["Bash(rm:*)", "!Bash(env *)"]),
            ),
            (
                "own exception, ask",
                settings(&["Bash"], &["Bash(rm:*)", "!Bash(env *)"], &[]),
            ),
        ] {
            basert_as_main(&rules, &line, what);
        }
    }

    /// `line` under `rules`, in both forms and both tools: decision,
    /// `deny_rule` and `asks` exactly as the baseline gives them.
    fn basert_as_main(rules: &Rules, line: &str, what: &str) {
        for tool in COMMAND_TOOLS {
            for call in both_forms(tool, line) {
                assert_eq!(
                    rules.decide(tool, &call, &cwd()),
                    base_decide(rules, tool, &call),
                    "{what} {tool} {call}"
                );
                assert_eq!(
                    rules.deny_rule(tool, &call, &cwd()),
                    base_deny_rule(rules, tool, &call),
                    "{what} {tool} {call}"
                );
                assert_eq!(
                    rules.asks(tool, &call, &cwd()),
                    base_asks(rules, tool, &call),
                    "{what} {tool} {call}"
                );
            }
        }
    }

    fn assert_denied(rules: &Rules, line: &str) {
        for tool in COMMAND_TOOLS {
            for call in both_forms(tool, line) {
                let got = rules.decide(tool, &call, &cwd());
                assert!(matches!(got, Decision::Deny(_)), "{tool} {call}: {got:?}");
                assert!(rules.deny_rule(tool, &call, &cwd()), "{tool} {call}");
            }
        }
    }

    /// A list's `!` exception that matches the command as
    /// written keeps that list off its wrapped readings, the deny and the
    /// ask list each on its own; one that does not match changes nothing.
    #[test]
    fn an_exception_for_the_command_as_written_keeps_its_list_off_the_wrapped_readings() {
        let list = ["Bash(*)", "!Bash(sudo apt *)"];
        for mode in MODES {
            for (what, rules) in [
                ("deny", rules_in(mode, &[], &[], &list)),
                ("ask", rules_in(mode, &["Bash"], &list, &[])),
            ] {
                for line in [
                    "sudo apt update",
                    "sudo apt update; rm -rf x",
                    "sudo apt-get x",
                ] {
                    basert_as_main(&rules, line, &format!("{mode} {what}"));
                }
            }
        }
        assert_denied(
            &settings(&[], &[], &["Bash(rm:*)", "!Bash(rm -i *)"]),
            "sudo rm x",
        );
        let tmp = settings(&[], &[], &["Bash(rm:*)", "!Bash(sudo rm /tmp/*)"]);
        basert_as_main(&tmp, "sudo rm /tmp/a", "tmp");
        assert_denied(&tmp, "sudo rm /etc/a");
        assert_denied(&tmp, "env sudo rm /tmp/a");
        // The deny list's exception never frees the ask list.
        let rules = settings(
            &["Bash(sudo:*)"],
            &["Bash(apt:*)"],
            &["Bash(*)", "!Bash(sudo apt *)"],
        );
        for tool in COMMAND_TOOLS {
            for call in both_forms(tool, "sudo apt update") {
                let got = rules.decide(tool, &call, &cwd());
                assert!(matches!(got, Decision::Ask(_)), "{tool} {call}: {got:?}");
                assert!(rules.asks(tool, &call, &cwd()), "{tool} {call}");
            }
        }
    }

    /// An ask rule meeting only a wrapped reading of an allowed command:
    /// under dontAsk it denies with the reason an ask rule's call gets;
    /// under plan it asks, as an ask rule on the plain command does there.
    /// Plan's refusal of a command no rule allows still stands.
    #[test]
    fn an_ask_rule_on_a_wrapped_reading_under_dont_ask_and_plan() {
        for tool in COMMAND_TOOLS {
            for call in both_forms(tool, "sudo rm x") {
                let dont_ask = rules_in("dontAsk", &["Bash(sudo:*)"], &["Bash(rm:*)"], &[]);
                assert_eq!(
                    dont_ask.decide(tool, &call, &cwd()),
                    Decision::Deny(format!(
                        "`{tool}` would ask for permission, and dontAsk mode denies it"
                    ))
                );
                let plain = string_call(tool, "rm x");
                assert_eq!(
                    dont_ask.decide(tool, &call, &cwd()),
                    dont_ask.decide(tool, &plain, &cwd())
                );
                let plan = rules_in("plan", &["Bash(sudo:*)"], &["Bash(rm:*)"], &[]);
                let got = plan.decide(tool, &call, &cwd());
                assert_eq!(got, Decision::Ask(format!("ask:{tool}")));
                assert_eq!(got, plan.decide(tool, &plain, &cwd()));
                let refused = rules_in("plan", &[], &["Bash(rm:*)"], &[]);
                let got = refused.decide(tool, &call, &cwd());
                assert!(matches!(got, Decision::Deny(_)), "{tool}: {got:?}");
            }
        }
    }

    /// An allow rule written for a wrapper or a path
    /// spelling keeps allowing what it names, in every mode that honours
    /// an allow.
    #[test]
    fn an_allow_rule_on_a_wrapper_or_a_path_keeps_allowing() {
        for (rule, line) in [
            ("Bash(./gradlew:*)", "./gradlew build"),
            ("Bash(sudo:*)", "sudo apt update"),
            ("Bash(/usr/bin/git:*)", "/usr/bin/git status"),
            ("Bash(env:*)", "env FOO=1 make"),
        ] {
            for mode in ["default", "acceptEdits", "dontAsk", "auto"] {
                let rules = rules_in(mode, &[rule], &[], &[]);
                for tool in COMMAND_TOOLS {
                    for call in both_forms(tool, line) {
                        let got = rules.decide(tool, &call, &cwd());
                        assert_eq!(got, Decision::Allow, "{mode} {tool} {call}");
                        assert_eq!(got, base_decide(&rules, tool, &call));
                        assert_eq!(
                            rules.deny_rule(tool, &call, &cwd()),
                            base_deny_rule(&rules, tool, &call)
                        );
                        assert_eq!(
                            rules.asks(tool, &call, &cwd()),
                            base_asks(&rules, tool, &call)
                        );
                    }
                }
            }
        }
    }

    /// A shell's script is read three levels deep; a fourth cuts the
    /// readings and fails closed under a deny rule.
    #[test]
    fn a_shell_script_is_read_to_a_fixed_depth() {
        let deny = settings(&[], &[], &["Bash(rm:*)"]);
        let three = json!({"command": ["sh", "-c", "sh -c \"sh -c 'rm -rf x'\""]});
        let four = json!({"command": ["sh", "-c", "sh -c \"sh -c 'sh -c ls'\""]});
        for tool in COMMAND_TOOLS {
            let got = deny.decide(tool, &three, &cwd());
            assert_eq!(
                got,
                Decision::Deny(format!("`{tool}` is denied by a permissions rule"))
            );
            assert!(!wrapped_readings(tool, &three).1, "{tool}");
            let got = deny.decide(tool, &four, &cwd());
            assert_eq!(
                got,
                Decision::Deny(format!(
                    "`{tool}` is wrapped too deeply to check against the deny rules"
                ))
            );
        }
    }

    /// Rule lists for the strictness sweep: program wildcards, exact
    /// commands quoted and spaced, `Bash(*)`, bare `Bash`, `Monitor(...)`
    /// alone, and each `!` exception after a rule it can carve. Two plain
    /// rules in one list match where either does, and an exception placed
    /// first frees nothing, so other pairs add no case.
    const SWEEP_LISTS: [&[&str]; 24] = [
        &["Bash"],
        &["Bash(*)"],
        &["Bash(rm:*)"],
        &["Bash(git:*)"],
        &["Bash(rm -rf 'my dir')"],
        &["Bash(rm -rf my dir)"],
        &["Bash(bash -c echo *)"],
        &["Monitor(rm *)"],
        &["Bash", "!Bash(rm:*)"],
        &["Bash(*)", "!Bash(rm:*)"],
        &["Monitor(rm *)", "!Bash(rm:*)"],
        &["Bash(*)", "!Bash(git push *)"],
        &["Bash(git:*)", "!Bash(git push *)"],
        &["Bash(git:*)", "!Bash(git status)"],
        &["Bash(rm:*)", "!Bash(rm -rf my dir)"],
        &["Bash(*)", "!Bash(rm -rf 'my dir')"],
        &["Bash(./gradlew:*)"],
        &["Bash(sudo:*)"],
        &["Bash(/usr/bin/git:*)"],
        &["Bash(env:*)"],
        &["Bash(*)", "!Bash(sudo apt *)"],
        &["Bash(rm:*)", "!Bash(sudo rm /tmp/*)"],
        &["Bash(rm:*)", "!Bash(rm -i *)"],
        &["Bash", "!Bash(env:*)"],
    ];

    /// Strings for the strictness sweep.
    const SWEEP_STRINGS: [&str; 42] = [
        "env -S'-i rm x'",
        "bash -c -o errexit 'rm x'",
        "bash -c +e 'rm x'",
        "xargs -iI rm",
        "env -a foo rm x",
        // 33 spelled `env`: past the cap, the readings cut.
        "/bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env /bin/env git status",
        "env -iu A rm x",
        "env -S'rm x'",
        "timeout --sig KILL 5 rm x",
        "env --unset=A rm x",
        "bash -c -e 'rm x'",
        "env -u rm ls",
        "sudo --frobnicate rm ls",
        "sudo apt update; rm -rf x",
        "sudo rm /tmp/a",
        "env sudo rm /tmp/a",
        "./gradlew build",
        "sudo apt update",
        "/usr/bin/git status",
        "env rm -rf build",
        "sudo -u root git push --force",
        "/bin/rm -rf 'my dir'",
        "bash -c 'rm -rf build'",
        "timeout 5 git status",
        "cmd /c git push --force",
        "\"rm\" -rf build",
        "  rm -rf build",
        "rm\t-rf build",
        "rm\n-rf build",
        "rm\u{a0}-rf build",
        "\"\" rm -rf build",
        "rm -rf 'my dir'",
        "rm -rf \"build",
        "ls; rm -rf build",
        "ls && rm -rf build",
        "FOO=1 rm -rf build",
        "bash -c \"echo hi; git push --force\"",
        "git status",
        "\"git\" status",
        "git \"push\" --force",
        "git  push --force",
        "",
    ];

    /// The modes `default_decision` and `decide_one` tell apart, and a
    /// refused settings file.
    const MODES: [&str; 7] = [
        "default",
        "plan",
        "acceptEdits",
        "bypassPermissions",
        "dontAsk",
        "auto",
        "refused",
    ];

    /// The earlier reading, kept apart from the code:
    /// a command rule matched a string by its raw text alone.
    fn raw_list(list: &[&str], tool: &str, input: &Value) -> bool {
        let raw = |rule: &str| {
            let rule = parse_rule(rule);
            (rule.tool == "Bash" || (rule.tool == "Monitor" && tool == "monitor"))
                && rule
                    .specifier
                    .as_ref()
                    .is_none_or(|s| bash_matches(s, input))
        };
        let mut hit = false;
        for rule in list {
            if let Some(pattern) = rule.strip_prefix('!') {
                hit = hit && !raw(pattern);
            } else if raw(rule) {
                hit = true;
            }
        }
        hit
    }

    /// The baseline's decision for a string read as its raw text, whose one rule
    /// list, of `kind`, matched or not (`raw_list`): `decide_one`'s order,
    /// deny, a refused file, ask, allow, the mode, dontAsk.
    fn raw_decision(rules: &Rules, kind: &str, hit: bool, tool: &str, call: &Value) -> Decision {
        if hit && kind == "deny" {
            return Decision::Deny(String::new());
        }
        if rules.refused {
            return Decision::Ask(String::new());
        }
        let decision = match (hit, kind) {
            (true, "ask") => Decision::Ask(String::new()),
            (true, "allow") => Decision::Allow,
            _ => rules.default_decision(tool, call),
        };
        match decision {
            Decision::Ask(_) if rules.default_mode == "dontAsk" => Decision::Deny(String::new()),
            other => other,
        }
    }

    /// The sweep's worker threads: at most 8, fewer on a smaller machine.
    fn sweep_threads() -> usize {
        std::thread::available_parallelism().map_or(1, |n| n.get().min(8))
    }

    #[test]
    fn the_sweep_runs_on_at_most_eight_threads() {
        assert!((1..=8).contains(&sweep_threads()));
    }

    /// One list's rows of the strictness sweep: how many, and each looser
    /// one. What depends on the list and the kind alone (the readings,
    /// whether a rule names one, the exception) is read once per kind.
    fn sweep(list: &[&str]) -> (usize, Vec<String>) {
        let (mut rows, mut looser) = (0, Vec::new());
        for line in SWEEP_STRINGS {
            for tool in COMMAND_TOOLS {
                let [call, array] = both_forms(tool, line);
                let hit = raw_list(list, tool, &call);
                let readings = [&call, &array].map(|input| wrapped_readings(tool, input));
                for (form, (found, _)) in ["string", "array"].iter().zip(&readings) {
                    if found.len() > WRAPPED_MAX {
                        looser.push(format!("{tool} {form} {line:?}: {} readings", found.len()));
                    }
                }
                // (c) The list's own `!` exception matches the command as
                // written: exactly the baseline's answer.
                let excepted = list.iter().any(|rule| {
                    rule.strip_prefix('!').is_some_and(|pattern| {
                        // `Bash` then the exception: freed exactly where
                        // the exception matches.
                        let freed = ["Bash", &format!("!{pattern}")];
                        !raw_list(&freed, tool, &call) || !raw_list(&freed, tool, &array)
                    })
                });
                for kind in ["deny", "ask", "allow"] {
                    let rules_for = |mode| match kind {
                        "deny" => rules_in(mode, &[], &[], list),
                        "ask" => rules_in(mode, &[], list, &[]),
                        _ => rules_in(mode, list, &[], &[]),
                    };
                    // (b) No deny or ask rule names a wrapped reading and
                    // no bound cut the readings: the mode never changes
                    // which rule names a reading.
                    let named = readings.each_ref().map(|(found, cut)| {
                        let rules = rules_for("default");
                        !excepted
                            && (*cut
                                || found.iter().any(|r| {
                                    rules.names(&rules.deny, tool, r, &cwd())
                                        || rules.names(&rules.ask, tool, r, &cwd())
                                }))
                    });
                    // `deny_rule` and `asks` never read the mode: each form's,
                    // and the baseline's, once per list and kind.
                    let flags = [&call, &array].map(|input| {
                        let rules = rules_for("default");
                        (
                            rules.asks(tool, input, &cwd()),
                            rules.deny_rule(tool, input, &cwd()),
                            base_deny_rule(&rules, tool, input),
                            base_asks(&rules, tool, input),
                        )
                    });
                    for mode in MODES {
                        let rules = rules_for(mode);
                        rows += 1;
                        let (string, words) = (
                            rules.decide(tool, &call, &cwd()),
                            rules.decide(tool, &array, &cwd()),
                        );
                        let raw = strictness(&raw_decision(&rules, kind, hit, tool, &call));
                        let (now, by_words) = (strictness(&string), strictness(&words));
                        if now < raw || now < by_words {
                            looser.push(format!(
                                "{mode} {kind} {list:?} {tool} {line:?}: {now} < raw {raw} or words {by_words}"
                            ));
                        }
                        // `asks` forces the prompt: the baseline's on the raw text
                        // is its ask list's match (one list here).
                        let asks = flags[0].0;
                        let raw_asks = kind == "ask" && hit;
                        let words_asks = flags[1].0;
                        if !asks && (raw_asks || words_asks) {
                            looser.push(format!(
                                "{mode} {kind} {list:?} {tool} {line:?}: asks {asks} < raw {raw_asks} or words {words_asks}"
                            ));
                        }
                        for (form, input, got, named, (asks, deny_rule, base_deny, base_ask)) in [
                            ("string", &call, string, named[0], flags[0]),
                            ("array", &array, words, named[1], flags[1]),
                        ] {
                            let base_decision = base_decide(&rules, tool, input);
                            let (new, base) = (strictness(&got), strictness(&base_decision));
                            // (a) Never looser than the baseline.
                            if new < base || (base_deny && !deny_rule) || (base_ask && !asks) {
                                looser.push(format!(
                                    "{mode} {kind} {list:?} {tool} {form} {line:?}: {new} < baseline {base}, deny_rule {deny_rule} < {base_deny}, asks {asks} < {base_ask}"
                                ));
                            }
                            if !named
                                && (got != base_decision
                                    || deny_rule != base_deny
                                    || asks != base_ask)
                            {
                                looser.push(format!(
                                    "{mode} {kind} {list:?} {tool} {form} {line:?}: unnamed but {got:?} != baseline {base_decision:?}, deny_rule {deny_rule} vs {base_deny}, asks {asks} vs {base_ask}"
                                ));
                            }
                        }
                    }
                }
            }
        }
        (rows, looser)
    }

    /// Every list of `SWEEP_LISTS` as the deny, the ask and the allow list,
    /// under every mode of `MODES`, against every `SWEEP_STRINGS` string as
    /// a `run_command` and as a `monitor`: the decision is never more
    /// lenient than the raw text's alone, than the same words as an
    /// array's, nor than the baseline (`base_decide`) for the string and
    /// for the array; `asks` and `deny_rule` never weaker than the
    /// baseline's for either. At most
    /// `sweep_threads` workers take the lists in turn: one thread per list
    /// starved timing tests running beside it.
    #[test]
    fn a_string_is_judged_at_least_as_strictly_as_its_raw_text_and_its_words() {
        let (mut rows, mut looser) = (0, Vec::new());
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..sweep_threads())
                .map(|_| {
                    scope.spawn(|| {
                        let (mut rows, mut looser) = (0, Vec::new());
                        loop {
                            let at = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(list) = SWEEP_LISTS.get(at) else {
                                return (rows, looser);
                            };
                            let (n, found) = sweep(list);
                            rows += n;
                            looser.extend(found);
                        }
                    })
                })
                .collect();
            for worker in workers {
                let (n, found) = worker.join().unwrap();
                rows += n;
                looser.extend(found);
            }
        });
        assert!(
            looser.is_empty(),
            "{} of {rows} rows looser, first: {:#?}",
            looser.len(),
            &looser[..looser.len().min(5)]
        );
    }

    /// A parity pin: settings hooks
    /// (`Governed`'s PreToolUse) and a mod's `tool.call` and `tool.check`
    /// (`mods::tools`) read `claude_tool_inputs`; a string `command` gives
    /// them what the array of the same words gives.
    #[test]
    fn parity_pin_hooks_and_mods_see_a_string_command_as_its_words() {
        let rules = settings(&[], &[], &["Bash(rm:*)"]);
        let cases: [(&str, &[&str], &str); 7] = [
            ("", &[], ""),
            (" \t ", &[], ""),
            ("ls", &["ls"], "ls"),
            (
                "echo \"a b\" && rm -rf build",
                &["echo", "a b", "&&", "rm", "-rf", "build"],
                "echo a b && rm -rf build",
            ),
            ("echo 'it\"s'", &["echo", "it\"s"], "echo it\"s"),
            (
                "FOO=1 rm -rf build",
                &["FOO=1", "rm", "-rf", "build"],
                "FOO=1 rm -rf build",
            ),
            ("rm -rf build", &["rm", "-rf", "build"], "rm -rf build"),
        ];
        for (line, words, seen) in cases {
            let string = json!({"command": line});
            let array = json!({"command": words});
            for call in [&string, &array] {
                assert_eq!(
                    claude_tool_inputs("run_command", call, &cwd())[0].1["command"],
                    seen,
                    "{call}"
                );
            }
            assert_eq!(
                rules.decide("run_command", &string, &cwd()),
                rules.decide("run_command", &array, &cwd()),
                "{line:?}"
            );
        }
        // An empty or blank string runs nothing, as an empty array.
        for call in [
            json!({"command": ""}),
            json!({"command": "  "}),
            json!({"command": []}),
        ] {
            assert!(matches!(
                crate::tools::run_command::call(&cwd(), &call),
                crate::model::ToolOutcome::Denied(_)
            ));
        }
    }

    #[test]
    fn a_double_slash_path_is_absolute() {
        let rules = settings(&["Read(//etc/hosts)"], &[], &[]);
        let outside = std::path::Path::new("/etc/hosts");
        assert_eq!(
            rules.decide(
                "read_file",
                &json!({"path": outside.to_string_lossy()}),
                &cwd()
            ),
            Decision::Allow
        );
    }

    #[test]
    fn a_bare_path_is_relative_to_cwd_and_globs_with_double_star() {
        // A deny rule, since an unmatched reader is allowed under the
        // default mode either way and would not show whether the glob hit.
        let dir = tempfile::tempdir().unwrap();
        let rules = settings(&[], &[], &["Read(src/**)"]);
        assert!(matches!(
            rules.decide("read_file", &json!({"path": "src/main.rs"}), dir.path()),
            Decision::Deny(_)
        ));
        assert_eq!(
            rules.decide("read_file", &json!({"path": "docs/x.md"}), dir.path()),
            Decision::Allow
        );
    }

    #[test]
    fn a_negation_carves_an_exception_out_of_a_preceding_deny() {
        let dir = tempfile::tempdir().unwrap();
        let rules = settings(&[], &[], &["Read(secrets/**)", "!Read(secrets/public.txt)"]);
        assert!(matches!(
            rules.decide("read_file", &json!({"path": "secrets/key.pem"}), dir.path()),
            Decision::Deny(_)
        ));
        assert!(!matches!(
            rules.decide(
                "read_file",
                &json!({"path": "secrets/public.txt"}),
                dir.path()
            ),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn a_webfetch_domain_specifier_matches_the_hosts_own_domain() {
        let rules = settings(&["WebFetch(domain:example.com)"], &[], &[]);
        assert_eq!(
            rules.decide("WebFetch", &json!({"url": "https://example.com/a"}), &cwd()),
            Decision::Allow
        );
        assert!(matches!(
            rules.decide("WebFetch", &json!({"url": "https://other.com/a"}), &cwd()),
            Decision::Ask(_)
        ));
    }

    #[test]
    fn an_mcp_server_wildcard_matches_every_tool_on_that_server() {
        let rules = settings(&["mcp__github__*"], &[], &[]);
        assert_eq!(
            rules.decide("mcp__github__create_issue", &Value::Null, &cwd()),
            Decision::Allow
        );
        assert!(matches!(
            rules.decide("mcp__slack__post_message", &Value::Null, &cwd()),
            Decision::Ask(_)
        ));
    }

    #[test]
    fn a_reader_runs_without_a_prompt_under_the_default_mode() {
        let rules = settings(&[], &[], &[]);
        assert!(matches!(
            rules.decide("list_dir", &Value::Null, &cwd()),
            Decision::Allow
        ));
        assert!(matches!(
            rules.decide("apply_patch", &Value::Null, &cwd()),
            Decision::Ask(_)
        ));
    }

    #[test]
    fn the_default_mode_asks_when_nothing_matches() {
        let rules = settings(&[], &[], &[]);
        assert!(matches!(
            rules.decide("run_command", &Value::Null, &cwd()),
            Decision::Ask(_)
        ));
    }

    #[test]
    fn plan_mode_denies_an_unmatched_call() {
        let mut rules = settings(&[], &[], &[]);
        rules.default_mode = "plan".to_string();
        assert!(matches!(
            rules.decide("apply_patch", &Value::Null, &cwd()),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn accept_edits_allows_file_tools_but_still_asks_for_a_command() {
        let mut rules = settings(&[], &[], &[]);
        rules.default_mode = "acceptEdits".to_string();
        assert_eq!(
            rules.decide("apply_patch", &Value::Null, &cwd()),
            Decision::Allow
        );
        assert!(matches!(
            rules.decide("run_command", &Value::Null, &cwd()),
            Decision::Ask(_)
        ));
    }

    #[test]
    fn bypass_permissions_allows_everything_unmatched() {
        let mut rules = settings(&[], &[], &[]);
        rules.default_mode = "bypassPermissions".to_string();
        assert_eq!(
            rules.decide("run_command", &Value::Null, &cwd()),
            Decision::Allow
        );
    }

    #[test]
    fn a_param_value_specifier_matches_a_field_in_the_input() {
        let rules = settings(&[], &[], &["list_dir(response_format:concise)"]);
        assert!(matches!(
            rules.decide("list_dir", &json!({"response_format": "concise"}), &cwd()),
            Decision::Deny(_)
        ));
        assert_eq!(
            rules.decide("list_dir", &json!({"response_format": "detailed"}), &cwd()),
            Decision::Allow
        );
    }

    #[test]
    fn read_and_edit_map_onto_read_file_and_apply_patch() {
        let rules = settings(&["Edit"], &[], &[]);
        assert_eq!(
            rules.decide("apply_patch", &json!({"path": "a.rs"}), &cwd()),
            Decision::Allow
        );
    }

    #[test]
    fn grep_and_glob_map_onto_grep_files_and_list_dir() {
        let rules = settings(&["Grep", "Glob"], &[], &[]);
        assert_eq!(
            rules.decide("grep_files", &json!({"path": "."}), &cwd()),
            Decision::Allow
        );
        assert_eq!(
            rules.decide("list_dir", &json!({"path": "."}), &cwd()),
            Decision::Allow
        );
    }

    #[test]
    fn a_denied_tool_with_no_specifier_denies_every_call() {
        let rules = settings(&[], &[], &["run_command"]);
        assert!(matches!(
            rules.decide("Bash", &json!({"command": ["ls"]}), &cwd()),
            Decision::Deny(_)
        ));
    }

    /// A patch is judged on every path it writes, a `Move to`
    /// destination and a later section included; deny wins, then ask, and
    /// an allow rule must cover every path.
    #[test]
    fn a_patch_is_judged_on_every_path_it_writes() {
        let patch =
            |text: &str| json!({"patch": format!("*** Begin Patch\n{text}\n*** End Patch")});
        let moved = patch("*** Update File: ok.txt\n*** Move to: secrets/x.txt\n@@\n-a\n+b");
        let deny = settings(&[], &[], &["Edit(secrets/**)"]);
        assert!(matches!(
            deny.decide("apply_patch", &moved, &cwd()),
            Decision::Deny(_)
        ));
        let ask = settings(&["Edit"], &["Edit(secrets/**)"], &[]);
        assert!(matches!(
            ask.decide("apply_patch", &moved, &cwd()),
            Decision::Ask(_)
        ));
        let two = patch("*** Add File: src/a.rs\n+x\n*** Add File: .env\n+y");
        let allow_src = settings(&["Edit(src/**)"], &[], &[]);
        assert!(matches!(
            allow_src.decide("apply_patch", &two, &cwd()),
            Decision::Ask(_)
        ));
        let only_src = patch("*** Add File: src/a.rs\n+x");
        assert_eq!(
            allow_src.decide("apply_patch", &only_src, &cwd()),
            Decision::Allow
        );
        assert_eq!(
            patch_paths(moved["patch"].as_str().unwrap()),
            vec!["ok.txt".to_string(), "secrets/x.txt".to_string()]
        );
    }

    /// A path is judged where it lands, so `./` and `..`
    /// spellings of a denied folder are denied too, on every route: a
    /// patch section, a `Move to` destination, and the claude_code
    /// bridge's `file_path`.
    #[test]
    fn a_deny_rule_holds_for_every_spelling_of_the_path() {
        let deny = settings(&[], &[], &["Edit(secrets/**)"]).with_mode("acceptEdits");
        let patch =
            |text: &str| json!({"patch": format!("*** Begin Patch\n{text}\n*** End Patch")});
        for spelled in [
            "./secrets/x.txt",
            "src/../secrets/y.txt",
            "a/./b/../../secrets/z",
        ] {
            let add = patch(&format!("*** Add File: {spelled}\n+x"));
            assert!(
                matches!(deny.decide("apply_patch", &add, &cwd()), Decision::Deny(_)),
                "Add File: {spelled}"
            );
            let moved = patch(&format!(
                "*** Update File: ok.txt\n*** Move to: {spelled}\n@@\n-a\n+b"
            ));
            assert!(
                matches!(
                    deny.decide("apply_patch", &moved, &cwd()),
                    Decision::Deny(_)
                ),
                "Move to: {spelled}"
            );
            assert!(
                matches!(
                    deny.decide("Edit", &json!({"file_path": spelled}), &cwd()),
                    Decision::Deny(_)
                ),
                "Edit file_path: {spelled}"
            );
        }
        let ok = patch("*** Add File: secrets/../ok.txt\n+x");
        assert_eq!(deny.decide("apply_patch", &ok, &cwd()), Decision::Allow);
        if cfg!(windows) {
            let upper = patch("*** Add File: SECRETS/x.txt\n+x");
            assert!(matches!(
                deny.decide("apply_patch", &upper, &cwd()),
                Decision::Deny(_)
            ));
        }
    }

    /// Claude Code hands a hook an absolute `file_path`; so does Omnix,
    /// normalised, for every path a patch writes.
    #[test]
    fn a_hook_sees_each_patch_path_absolute_and_normalised() {
        let root = cwd();
        let patch =
            json!({"patch": "*** Begin Patch\n*** Add File: ./a/../.env\n+x\n*** End Patch"});
        let inputs = claude_tool_inputs("apply_patch", &patch, &root);
        assert_eq!(
            inputs,
            vec![(
                "Write",
                json!({"file_path": absolute_under(&root, ".env"), "content": "x"})
            )]
        );
    }

    /// A hook that scans what is written gets each
    /// file's text in the field Claude Code's own `Write` or `Edit` carries.
    #[test]
    fn a_hook_sees_each_patch_file_as_the_write_or_edit_that_writes_it() {
        let root = cwd();
        let text = [
            "*** Begin Patch",
            "*** Add File: a.md",
            "+one",
            "+two",
            "*** Update File: b.md",
            "*** Move to: c.md",
            "@@",
            " keep",
            "-old",
            "+new",
            "*** Delete File: d.md",
            "*** End Patch",
        ]
        .join("\n");
        let patch = json!({"patch": text});
        let edit = json!({"old_string": "keep\nold", "new_string": "keep\nnew"});
        let with_path = |mut v: Value, path: &str| {
            v["file_path"] = json!(absolute_under(&root, path));
            v
        };
        assert_eq!(
            claude_tool_inputs("apply_patch", &patch, &root),
            vec![
                ("Write", with_path(json!({"content": "one\ntwo"}), "a.md")),
                ("Edit", with_path(edit.clone(), "b.md")),
                ("Edit", with_path(edit, "c.md")),
                (
                    "Edit",
                    with_path(json!({"old_string": "", "new_string": ""}), "d.md")
                ),
            ]
        );
    }

    /// A Windows short name (`CREDEN~1`) is the folder it names: a deny rule
    /// on the long name refuses a write spelled with the short one, and a
    /// hook is handed the long name.
    #[cfg(windows)]
    #[test]
    fn a_short_name_spelling_of_a_denied_folder_is_denied() {
        let root = tempfile::tempdir().unwrap();
        let long = root.path().join("credentials_store");
        std::fs::create_dir(&long).unwrap();
        std::fs::write(long.join("k.txt"), "k").unwrap();
        let out = crate::process::command("cmd")
            .args(["/C", "for %I in (credentials_store) do @echo %~snxI"])
            .current_dir(root.path())
            .output()
            .unwrap();
        let short = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if short.is_empty() || short.eq_ignore_ascii_case("credentials_store") {
            eprintln!("skipping: this volume makes no 8.3 names");
            return;
        }
        let rules = settings(&["Edit"], &[], &["Edit(credentials_store/**)"]);
        let patch = json!({"patch": format!("*** Begin Patch\n*** Update File: {short}/k.txt\n@@\n-k\n+x\n*** End Patch")});
        assert!(
            matches!(
                rules.decide("apply_patch", &patch, root.path()),
                Decision::Deny(_)
            ),
            "{short}"
        );
        let inputs = claude_tool_inputs("apply_patch", &patch, root.path());
        let hooked = inputs[0].1["file_path"].as_str().unwrap();
        assert!(hooked.contains("credentials_store"), "{hooked}");
    }

    #[test]
    fn a_lexical_normalisation_never_climbs_above_its_root() {
        assert_eq!(normalize_lexical("/w/./a/../b"), "/w/b");
        assert_eq!(normalize_lexical("/../../x"), "/x");
        assert_eq!(normalize_lexical("C:/w/../../x"), "C:/x");
        assert_eq!(normalize_lexical("/"), "/");
    }

    #[test]
    fn an_agent_rule_names_one_subagent_type() {
        let rules = settings(&[], &[], &["Agent(scout)"]);
        assert!(matches!(
            rules.decide(
                "spawn_agent",
                &json!({"task": "x", "subagent_type": "scout"}),
                &cwd()
            ),
            Decision::Deny(_)
        ));
        assert!(matches!(
            rules.decide(
                "spawn_agent",
                &json!({"task": "x", "subagent_type": "reviewer"}),
                &cwd()
            ),
            Decision::Ask(_)
        ));
    }

    #[test]
    fn a_general_purpose_deny_holds_for_an_untyped_spawn() {
        let rules = settings(&[], &[], &["Agent(general-purpose)"]);
        for input in [
            json!({"task": "x"}),
            json!({"task": "x", "subagent_type": "general-purpose"}),
        ] {
            assert!(
                matches!(
                    rules.decide("spawn_agent", &input, &cwd()),
                    Decision::Deny(_)
                ),
                "{input}"
            );
        }
        assert!(matches!(
            rules.decide(
                "spawn_agent",
                &json!({"task": "x", "subagent_type": "reviewer"}),
                &cwd()
            ),
            Decision::Ask(_)
        ));
        // The tool itself stays offered for the types still allowed.
        assert!(!matches!(
            rules.decide("spawn_agent", &Value::Null, &cwd()),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn dont_ask_denies_what_would_otherwise_prompt_and_runs_readers_and_allowed_calls() {
        let rules =
            settings(&["Bash(cargo test:*)"], &["Bash(git push:*)"], &[]).with_mode("dontAsk");
        assert!(matches!(
            rules.decide(
                "run_command",
                &json!({"command": ["npm", "install"]}),
                &cwd()
            ),
            Decision::Deny(_)
        ));
        assert!(matches!(
            rules.decide("run_command", &json!({"command": ["git", "push"]}), &cwd()),
            Decision::Deny(_)
        ));
        assert!(matches!(
            rules.decide(
                "apply_patch",
                &json!({"patch": "*** Begin Patch\n*** Add File: a.txt\n+x\n*** End Patch"}),
                &cwd()
            ),
            Decision::Deny(_)
        ));
        assert_eq!(
            rules.decide(
                "run_command",
                &json!({"command": ["cargo", "test", "--lib"]}),
                &cwd()
            ),
            Decision::Allow
        );
        assert_eq!(
            rules.decide("read_file", &json!({"path": "a.txt"}), &cwd()),
            Decision::Allow
        );
    }

    /// `Rules` alone reads `auto` as `default`; the
    /// classifier stands after it, in `Governed` (`auto.rs`).
    #[test]
    fn auto_falls_back_as_default_does_before_the_classifier_judges() {
        let rules = settings(&[], &[], &[]).with_mode("auto");
        assert!(matches!(
            rules.decide(
                "run_command",
                &json!({"command": ["npm", "install"]}),
                &cwd()
            ),
            Decision::Ask(_)
        ));
        assert_eq!(
            rules.decide("read_file", &json!({"path": "a.txt"}), &cwd()),
            Decision::Allow
        );
    }

    #[test]
    fn auto_and_dont_ask_never_allow_a_deny_listed_or_unmatched_risky_call() {
        for mode in ["auto", "dontAsk"] {
            let rules = settings(&[], &[], &["Bash(rm:*)", "Read(.env)"]).with_mode(mode);
            for (tool, input) in [
                ("run_command", json!({"command": ["rm", "-rf", "build"]})),
                ("read_file", json!({"path": ".env"})),
                (
                    "run_command",
                    json!({"command": ["curl", "https://example.com"]}),
                ),
                ("spawn_agent", json!({"task": "x"})),
            ] {
                assert_ne!(
                    rules.decide(tool, &input, &cwd()),
                    Decision::Allow,
                    "{mode} {tool} {input}"
                );
            }
        }
    }

    /// `disableAutoMode: "disable"` holds `auto` to
    /// `default`, as Claude Code starts such a session in Manual.
    #[test]
    fn disable_auto_mode_holds_auto_to_default() {
        let disabled = PermissionsSettings {
            disable_auto_mode: Some("disable".into()),
            default_mode: Some("auto".into()),
            ..Default::default()
        };
        assert_eq!(Rules::from_settings(&disabled).mode(), "default");
        assert_eq!(
            Rules::from_settings(&disabled).with_mode("auto").mode(),
            "default"
        );
        assert_eq!(
            Rules::from_settings(&PermissionsSettings::default())
                .with_mode("auto")
                .mode(),
            "auto"
        );
    }

    #[test]
    fn a_trailing_space_star_also_matches_the_bare_command() {
        let rules = settings(&["Bash(git log *)", "Bash(ls:*)"], &[], &[]);
        for argv in [
            json!(["git", "log"]),
            json!(["git", "log", "-5"]),
            json!(["ls"]),
        ] {
            assert_eq!(
                rules.decide("run_command", &json!({"command": argv}), &cwd()),
                Decision::Allow,
                "{argv}"
            );
        }
        assert_ne!(
            rules.decide("run_command", &json!({"command": ["lsof"]}), &cwd()),
            Decision::Allow
        );
        assert_ne!(
            rules.decide("run_command", &json!({"command": ["git", "logs"]}), &cwd()),
            Decision::Allow
        );
    }

    #[test]
    fn a_deny_rule_matches_a_command_with_a_newline_in_an_argument() {
        let rules = settings(&["Bash"], &[], &["Bash(rm *)"]);
        assert!(matches!(
            rules.decide(
                "run_command",
                &json!({"command": ["rm", "-rf", "a\nb"]}),
                &cwd()
            ),
            Decision::Deny(_)
        ));
        assert!(matches!(
            rules.decide(
                "run_command",
                &json!({"command": "rm -rf \"a\nb\""}),
                &cwd()
            ),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn a_refused_settings_file_parks_every_call_a_deny_rule_does_not_refuse() {
        let refused = PermissionsSettings {
            refused: true,
            deny: vec!["Bash(rm:*)".into()],
            allow: vec!["Read".into()],
            ..Default::default()
        };
        for mode in [
            "bypassPermissions",
            "acceptEdits",
            "auto",
            "default",
            "dontAsk",
            "plan",
        ] {
            let rules = Rules::from_settings(&refused).with_mode(mode);
            assert_eq!(rules.mode(), "default", "{mode}");
            assert!(matches!(
                rules.decide("read_file", &json!({"path": "a.txt"}), &cwd()),
                Decision::Ask(_)
            ));
            assert!(matches!(
                rules.decide("run_command", &json!({"command": ["ls"]}), &cwd()),
                Decision::Ask(_)
            ));
            assert!(matches!(
                rules.decide("run_command", &json!({"command": ["rm", "x"]}), &cwd()),
                Decision::Deny(_)
            ));
        }
        assert_eq!(
            Rules::from_settings(&PermissionsSettings::default())
                .with_mode("bypassPermissions")
                .mode(),
            "bypassPermissions"
        );
    }
}

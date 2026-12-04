//! The events of this cut (`docs/omnix.md` 4.18): which Omnix raises, which
//! Claude Code names but Omnix does not raise, the pattern grammar of
//! `on`, the fields each event pins and the result shape each answers.

use serde_json::Value;

/// The settings hook events Omnix raises (`conventions::hooks`), each also
/// a mod event `classic.<Event>`; `ApprovalRequested` and
/// `ApprovalResolved` are Omnix's own.
pub const CLASSIC: [&str; 23] = [
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PermissionRequest",
    "PostToolUse",
    "PostToolUseFailure",
    "Stop",
    "SubagentStart",
    "SubagentStop",
    "Notification",
    "PreCompact",
    "PostCompact",
    "SessionEnd",
    "StopFailure",
    "PostToolBatch",
    "InstructionsLoaded",
    "PermissionDenied",
    "CwdChanged",
    "FileChanged",
    "PreModelSwitch",
    "PostModelSwitch",
    "ApprovalRequested",
    "ApprovalResolved",
];

/// The engine events Omnix raises (docs/omnix.md 4.18).
pub const ENGINE: &[&str] = &[
    "session.start",
    "session.end",
    "turn.start",
    "turn.complete",
    "prompt.submit",
    "prompt.compose",
    "tool.call",
    "tool.check",
    "tool.describe",
    "command.run",
    "command.describe",
    "state.get",
    "state.set",
    "agent.spawn",
    "agent.offer",
    "plugin.register",
    "engine.create",
    "ui.render",
    "ui.resolve",
    "ui.press",
    "ui.input",
    "ui.select",
    "ui.fault",
];

/// The events behind a call on `$` Omnix answers.
pub const OPS: &[&str] = &[
    "ui.open",
    "ui.close",
    "ui.panes",
    "ui.invalidate",
    "ui.status",
    "ui.toast",
    "ui.log",
    "state.get",
    "state.set",
    "store.get",
    "store.set",
    "store.delete",
    "store.keys",
    "clock.now",
    "clock.sleep",
    "clock.after",
    "clock.every",
    "tool.list",
    "tool.register",
    "command.list",
    "command.register",
    "session.id",
    "session.cwd",
    "session.root",
    "session.model",
    "session.turns",
    "session.messages",
    "session.usage",
    "turn.abort",
    "model.complete",
    "agent.list",
    "fs.read",
    "fs.write",
    "fs.list",
    "fs.exists",
    "fs.remove",
    "process.run",
    "http.fetch",
    "settings.read",
    "env.get",
    "env.set",
];

/// The calls on `$` that are an engine event's own call form: the engine
/// raises that event (the caller skipped) rather than an op event.
pub const CALL_FORMS: &[&str] = &[
    "tool.call",
    "tool.check",
    "prompt.submit",
    "agent.spawn",
    "command.run",
];

/// The calls on `$` the host answers (`mods::Ops`), on a worker thread.
pub const HOST_OPS: &[&str] = &[
    "session.root",
    "session.model",
    "session.turns",
    "session.messages",
    "session.usage",
    "tool.list",
    "tool.call",
    "tool.check",
    "prompt.submit",
    "agent.spawn",
    "agent.list",
    "turn.abort",
    "model.complete",
    "settings.read",
    "process.run",
];

/// The nouns `$` carries in this cut; `engine.create` adds others, never
/// replaces one of these.
pub const NOUNS: &[&str] = &[
    "plugin", "ui", "state", "store", "clock", "tool", "command", "session", "turn", "prompt",
    "model", "agent", "fs", "process", "http", "settings", "env",
];

/// Events Claude Code names that this cut does not raise: an `on` of one
/// is a validate warning and never fires, so a Claude Code mod still loads.
pub const NOT_RAISED: &[&str] = &[
    "turn.step",
    "process.spawn",
    "session.compact",
    "session.receive",
    "session.append",
    "session.send",
    "session.attach",
    "session.detach",
    "session.measure",
    "prompt.section",
    "prompt.context",
    "prompt.attachment",
    "prompt.mention",
    "prompt.fill",
    "prompt.suggest",
    "prompt.edit",
    "prompt.autocomplete",
    "prompt.read",
    "config.set",
    "config.describe",
    "config.list",
    "telemetry.log",
    "telemetry.mark",
    "skill.prompt",
    "attribution.text",
    "ui.message",
    "ui.scroll",
    "ui.focus",
    "ui.notice",
    "ui.selection",
    "ui.copy",
    "ui.blit",
    "ui.ask",
    "model.classify",
    "model.fork",
    "audio.play",
    "audio.speak",
    "mcp.call",
    "mcp.connect",
    "session.repo",
    "session.surface",
    "session.surfaces",
    "session.authorize",
    "session.version",
    "fs.stat",
    "fs.ancestors",
    "agent.register",
];

/// The classic events Claude Code names that Omnix's settings hooks never
/// raise: the one list, kept beside the events in `conventions::hooks`.
pub use crate::conventions::hooks::NOT_RAISED as CLASSIC_NOT_RAISED;

/// Events whose answer can refuse something, which `validate` names as
/// `gating hook with .catch:` or `without`; every event behind a `$` call is
/// one too (`is_gating`).
pub const GATING: &[&str] = &[
    "tool.call",
    "tool.check",
    "prompt.submit",
    "plugin.register",
    "command.run",
    "agent.offer",
];

/// Whether this cut raises `event`.
pub fn is_raised(event: &str) -> bool {
    ENGINE.contains(&event)
        || OPS.contains(&event)
        || event
            .strip_prefix("classic.")
            .is_some_and(|c| CLASSIC.contains(&c))
}

/// Whether Claude Code names `event` (raised here or not).
pub fn is_known(event: &str) -> bool {
    is_raised(event)
        || NOT_RAISED.contains(&event)
        || event
            .strip_prefix("classic.")
            .is_some_and(|c| CLASSIC_NOT_RAISED.contains(&c))
}

/// Whether a hook on `event` gates: its answer can refuse.
pub fn is_gating(event: &str) -> bool {
    GATING.contains(&event) || (OPS.contains(&event) && !ENGINE.contains(&event))
}

/// What `validate` says about one `on` pattern: `None` when it names an
/// event this cut raises (or a glob or negation, which select among them),
/// else the warning.
pub fn pattern_warning(pattern: &str) -> Option<String> {
    let name = pattern.strip_prefix('!').unwrap_or(pattern);
    if name == "*" || name.ends_with(".*") {
        return None;
    }
    if is_raised(name) {
        None
    } else if is_known(name) {
        Some(format!(
            "`{name}` is not raised by Omnix; the hook never runs"
        ))
    } else {
        Some(format!("`{name}` is not an event; the hook never runs"))
    }
}

/// Claude Code's pattern grammar: an event name, a namespace glob
/// (`tool.*`, `classic.*`), `*`, or a negation (`!tool.describe`). `*` and a
/// negation never select a `telemetry` event.
pub fn pattern_matches(pattern: &str, event: &str) -> bool {
    let telemetry = event.starts_with("telemetry.");
    if let Some(negated) = pattern.strip_prefix('!') {
        return !telemetry && !pattern_matches(negated, event);
    }
    if pattern == "*" {
        return !telemetry;
    }
    if let Some(ns) = pattern.strip_suffix(".*") {
        return event
            .strip_prefix(ns)
            .is_some_and(|rest| rest.starts_with('.'));
    }
    pattern == event
}

/// The fields a hook may not change when it passes `e` on: a changed value
/// fails the hook, a missing one is put back.
pub fn pinned(event: &str) -> &'static [&'static str] {
    match event {
        "tool.call" => &["tool", "tool_use_id", "agentId"],
        "tool.check" => &[
            "tool",
            "input",
            "tool_use_id",
            "agentId",
            "ceiling",
            "isReadOnly",
        ],
        "prompt.submit" => &["origin"],
        "command.run" => &["command"],
        "plugin.register" => &["name", "tier", "root", "version", "provenance", "uses"],
        "agent.spawn" => &[
            "tool_use_id",
            "model",
            "cwd",
            "isolation",
            "name",
            "fork",
            "isTeammate",
            "workflow",
            "parentModel",
            "permissionMode",
            "parentAgentId",
            "provider",
        ],
        "ui.render" => &["surface", "component", "requestId", "viewport"],
        "ui.press" | "ui.input" | "ui.select" => {
            &["plugin", "element", "component", "requestId", "surface"]
        }
        "state.get" | "state.set" => &["plugin", "key", "id", "previous"],
        _ if event.starts_with("classic.") => &[
            "session_id",
            "hook_event_name",
            "cwd",
            "tool_name",
            "tool_use_id",
            "transcript_path",
        ],
        _ => &[],
    }
}

/// Checks a hook's answer against the event's result shape: `Err` says what
/// was expected.
pub fn check_result(event: &str, value: &Value) -> Result<(), String> {
    let obj = value
        .as_object()
        .ok_or_else(|| format!("{event} answers an object, not {}", kind(value)))?;
    let string = |key: &str| obj.get(key).is_some_and(Value::is_string);
    let ok = match event {
        "tool.call" => string("deny") || obj.contains_key("result") || obj.contains_key("ref"),
        "tool.check" => {
            obj.get("decision")
                .and_then(Value::as_str)
                .is_some_and(|d| matches!(d, "allow" | "ask" | "deny"))
                && obj.get("decider").is_none_or(|d| d == "person")
        }
        "prompt.submit" => string("drop") || string("text"),
        "plugin.register" => obj.get("allow") == Some(&Value::Bool(true)) || string("refuse"),
        "agent.offer" => obj.get("isOffered").is_some_and(Value::is_boolean),
        "agent.spawn" => string("deny") || obj.contains_key("agentId"),
        "ui.render" => string("type"),
        "ui.press" | "ui.input" | "ui.select" => string("deny") || obj.contains_key("value"),
        // Every `shared` section before every `session` one.
        "prompt.compose" => obj
            .get("sections")
            .and_then(Value::as_array)
            .is_some_and(|list| {
                let scopes: Vec<&str> = list.iter().filter_map(|s| s["scope"].as_str()).collect();
                scopes.len() == list.len()
                    && list.iter().all(|s| s["text"].is_string())
                    && !scopes
                        .windows(2)
                        .any(|w| w[0] == "session" && w[1] == "shared")
            }),
        _ if is_op(event) => obj.contains_key("value") || string("deny"),
        _ => true,
    };
    if ok {
        Ok(())
    } else {
        Err(format!("{event} answers {}", expected(event)))
    }
}

/// Whether `event` is the event of a pure call on `$` (no engine event of
/// the same name).
pub fn is_op(event: &str) -> bool {
    OPS.contains(&event) && !ENGINE.contains(&event)
}

fn expected(event: &str) -> &'static str {
    match event {
        "tool.call" => "{ result }, { deny } or what next(e) resolved",
        "tool.check" => "{ decision: 'allow' | 'ask' | 'deny', decider?: 'person' }",
        "prompt.submit" => "{ text } or { drop }",
        "plugin.register" => "{ allow: true } or { refuse }",
        "agent.offer" => "{ isOffered }",
        "agent.spawn" => "{ model, agentId } or { deny }",
        "ui.render" => "a tree { type, props, children } or what next(e) resolved",
        "ui.press" | "ui.input" | "ui.select" => "what next(e) resolved, or { deny }",
        "prompt.compose" => {
            "{ sections: { id, text, scope }[] }, every shared before every session"
        }
        _ => "{ value } or { deny }",
    }
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn patterns_follow_the_reference_grammar() {
        assert!(pattern_matches("tool.call", "tool.call"));
        assert!(pattern_matches("tool.*", "tool.check"));
        assert!(!pattern_matches("tool.*", "tools.x"));
        assert!(pattern_matches("classic.*", "classic.PreToolUse"));
        assert!(pattern_matches("*", "ui.render"));
        assert!(!pattern_matches("*", "telemetry.log"));
        assert!(pattern_matches("!tool.describe", "tool.call"));
        assert!(!pattern_matches("!tool.describe", "tool.describe"));
        assert!(!pattern_matches("!tool.*", "tool.call"));
    }

    #[test]
    fn unknown_and_unraised_events_warn() {
        assert!(pattern_warning("tool.call").is_none());
        assert!(pattern_warning("classic.PreToolUse").is_none());
        // The events it raised validate as raised.
        for event in [
            "PermissionDenied",
            "CwdChanged",
            "FileChanged",
            "PreModelSwitch",
            "PostModelSwitch",
            "ApprovalRequested",
            "ApprovalResolved",
        ] {
            assert!(
                pattern_warning(&format!("classic.{event}")).is_none(),
                "{event}"
            );
        }
        assert!(pattern_warning("tool.*").is_none());
        assert!(pattern_warning("turn.step").unwrap().contains("not raised"));
        assert!(
            pattern_warning("classic.Setup")
                .unwrap()
                .contains("not raised")
        );
        assert!(
            pattern_warning("tool.cal")
                .unwrap()
                .contains("not an event")
        );
    }

    #[test]
    fn results_are_checked_per_event() {
        assert!(check_result("tool.call", &json!({"deny": "no"})).is_ok());
        assert!(check_result("tool.call", &json!({"ok": 1})).is_err());
        assert!(check_result("tool.check", &json!({"decision": "ask"})).is_ok());
        assert!(check_result("tool.check", &json!({"decision": "maybe"})).is_err());
        assert!(check_result("prompt.submit", &json!({"text": "x"})).is_ok());
        assert!(check_result("prompt.submit", &json!({"drop": "x"})).is_ok());
        assert!(check_result("prompt.submit", &json!("x")).is_err());
        assert!(check_result("store.get", &json!({"value": "x"})).is_ok());
        assert!(pattern_warning("session.end").is_none());
        assert!(pattern_warning("ui.render").is_none());
        assert!(pattern_warning("turn.step").unwrap().contains("not raised"));
        assert!(check_result("turn.start", &json!({})).is_ok());
    }

    #[test]
    fn gating_events_are_the_refusing_ones() {
        assert!(is_gating("tool.call"));
        assert!(is_gating("clock.sleep"));
        assert!(!is_gating("turn.complete"));
        assert!(!is_gating("ui.render"));
    }
}

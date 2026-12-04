//! `tool.call` and `tool.check` on the own loop (`docs/omnix.md` 4.18):
//! the bridge between `conventions::Governed` and the chain.
//!
//! A mod sees the call in Claude Code's spelling, as a settings hook does:
//! `e` is `{ tool, tool_use_id, ...input }` with the tool's Claude Code name
//! and input (`Bash`'s `command`, `Edit`'s `file_path`), a patch one call
//! per file it writes. The core is the whole gate (`PreToolUse`, the rules,
//! the park, the tool, `PostToolUse`), so `classic.PreToolUse` fires inside
//! `tool.call`, beneath every mod's hook, as Claude Code nests them.

use std::cell::RefCell;
use std::path::Path;

use serde_json::{Map, Value, json};

use super::Link;
use crate::conventions::permissions::{
    Decision, claude_name, claude_tool_inputs, claude_tool_response,
};
use crate::model::{ToolOutcome, call_site};

/// The fields of `e` that are the call's own, not its input.
const OWN: [&str; 3] = ["tool", "tool_use_id", "agentId"];

/// The input fields holding a path.
const PATHS: [&str; 3] = ["file_path", "path", "notebook_path"];

/// `input` with every path field in forward slashes, the one normalisation
/// a mod's `e` gets: a hook's `/(^|\/)\.env$/` matches on Windows as it does
/// elsewhere. The tool still runs on its own spelling.
fn slashed(input: &Value) -> Value {
    let mut out = input.clone();
    if let Value::Object(map) = &mut out {
        for key in PATHS {
            if let Some(Value::String(path)) = map.get_mut(key) {
                *path = path.replace('\\', "/");
            }
        }
    }
    out
}

/// Runs `name(args)` through every mod's `tool.call` hook, `gate` the core.
pub fn call(
    link: &Link,
    cwd: &Path,
    name: &str,
    args: &Value,
    gate: &dyn Fn(&Value) -> ToolOutcome,
) -> ToolOutcome {
    let id = call_site().map(|s| s.id).unwrap_or_default();
    let inputs: Vec<(String, Value)> = claude_tool_inputs(name, args, cwd)
        .into_iter()
        .map(|(tool, input)| (tool.to_string(), input))
        .collect();
    // The call's row is a render site (`ToolUse`, then `ToolResult`), in
    // Claude Code's name and input, its first call's for a patch.
    let tool = inputs
        .first()
        .map(|(t, _)| t.clone())
        .unwrap_or_else(|| claude_name(name).to_string());
    let input = inputs
        .first()
        .map(|(_, i)| slashed(i))
        .unwrap_or(Value::Null);
    if !id.is_empty() {
        link.host.render_site(
            "ToolUse",
            &id,
            &link.scope,
            json!({"tool": tool, "input": input}),
        );
    }
    let outcome = if !link.host.hooks("tool.call", &link.scope) || registered(link, name) {
        gate(args)
    } else {
        run(link, cwd, name, &inputs, 0, args.clone(), &id, gate)
    };
    if !id.is_empty() && !matches!(outcome, ToolOutcome::Proposed(_)) {
        let answer = result_of(name, &outcome, &id, cwd);
        let is_error = !matches!(outcome, ToolOutcome::Ok(_)) || answer["isError"] == true;
        link.host.render_site(
            "ToolResult",
            &id,
            &link.scope,
            json!({"tool": tool, "result": answer.get("result").cloned().unwrap_or(answer["deny"].clone()), "isError": is_error}),
        );
    }
    outcome
}

/// The chain for the `i`th Claude Code call `name` stands for, whose core
/// is the next one's chain, the last one's the gate.
#[allow(clippy::too_many_arguments)]
fn run(
    link: &Link,
    cwd: &Path,
    name: &str,
    inputs: &[(String, Value)],
    i: usize,
    args: Value,
    id: &str,
    gate: &dyn Fn(&Value) -> ToolOutcome,
) -> ToolOutcome {
    let Some((tool, input)) = inputs.get(i) else {
        return gate(&args);
    };
    let mut e = Map::new();
    e.insert("tool".into(), json!(tool));
    e.insert("tool_use_id".into(), json!(id));
    if let Value::Object(fields) = &slashed(input) {
        for (k, v) in fields {
            if !OWN.contains(&k.as_str()) {
                e.insert(k.clone(), v.clone());
            }
        }
    }
    let stash: RefCell<Option<(ToolOutcome, Value)>> = RefCell::new(None);
    let mut core = |e: Value| -> Value {
        let next = match map_back(name, tool, &args, input, &e) {
            Ok(next) => next,
            Err(reason) => {
                let answer = json!({"deny": reason});
                *stash.borrow_mut() = Some((ToolOutcome::Denied(reason), answer.clone()));
                return answer;
            }
        };
        let outcome = run(link, cwd, name, inputs, i + 1, next, id, gate);
        let answer = result_of(name, &outcome, id, cwd);
        *stash.borrow_mut() = Some((outcome, answer.clone()));
        answer
    };
    let answer = link
        .host
        .dispatch("tool.call", Value::Object(e), &link.scope, &mut core);
    outcome_of(answer, stash.into_inner())
}

/// The core's answer as Claude Code's `{ ref, result, text, isError }`,
/// or `{ deny }` for a call the gate refused.
pub fn result_of(name: &str, outcome: &ToolOutcome, id: &str, cwd: &Path) -> Value {
    match outcome {
        ToolOutcome::Ok(v) => json!({
            "ref": id,
            "result": claude_tool_response(name, v, cwd),
            "text": text_of(v),
            "isError": v.get("is_error") == Some(&Value::Bool(true)),
        }),
        ToolOutcome::Denied(reason) => json!({"deny": reason}),
        ToolOutcome::Proposed(_) => json!({
            "ref": id,
            "result": null,
            "text": "waiting for the person's decision",
            "isError": false,
        }),
        ToolOutcome::Crashed(reason) => json!({
            "ref": id,
            "result": null,
            "text": reason,
            "isError": true,
        }),
    }
}

fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other
            .get("output")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| other.to_string()),
    }
}

/// What the chain's answer means for the loop: the gate's own outcome when
/// a hook passed its answer up, a refusal for `{ deny }`, the hook's
/// `{ result }` when it answered in the tool's place.
fn outcome_of(answer: Result<Value, String>, stash: Option<(ToolOutcome, Value)>) -> ToolOutcome {
    let answer = match answer {
        Ok(v) => v,
        Err(e) => {
            return match stash {
                Some((outcome, _)) => outcome,
                None => ToolOutcome::Denied(format!("the mods' tool.call chain failed: {e}")),
            };
        }
    };
    if let Some(reason) = answer.get("deny").and_then(Value::as_str) {
        return ToolOutcome::Denied(reason.to_string());
    }
    if let Some((outcome, core)) = stash
        && answer.get("ref").is_some()
        && answer.get("result") == core.get("result")
    {
        return outcome;
    }
    match answer.get("result") {
        Some(result) if answer.get("isError") == Some(&Value::Bool(true)) => {
            let text = answer
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| text_of(result));
            ToolOutcome::Denied(text)
        }
        Some(result) => ToolOutcome::Ok(result.clone()),
        None => ToolOutcome::Denied("a mod answered tool.call without a result".into()),
    }
}

/// The call's Omnix arguments after a hook passed `e` on: the original
/// ones when the input is unchanged, else the Claude Code input mapped back
/// where Omnix can (a command, a read, a spawn, a tool with no Claude Code
/// spelling of its own); any other rewrite refuses the call.
fn map_back(
    name: &str,
    tool: &str,
    original: &Value,
    before: &Value,
    e: &Value,
) -> Result<Value, String> {
    let mut after = e.as_object().cloned().unwrap_or_default();
    for key in OWN {
        after.remove(key);
    }
    let after = Value::Object(after);
    let before_fields = match &slashed(before) {
        Value::Object(map) => {
            let mut map = map.clone();
            for key in OWN {
                map.remove(key);
            }
            Value::Object(map)
        }
        other => other.clone(),
    };
    if after == before_fields {
        return Ok(original.clone());
    }
    let mut args = original.clone();
    // Only a field the hook changed is taken: one it passed on as it came
    // (a path in forward slashes among them) keeps the tool's own spelling.
    let changed = |from: &str| {
        after
            .get(from)
            .filter(|v| before_fields.get(from) != Some(*v))
    };
    // A field the hook removed, or set to null, is gone from the call; one
    // it changed is taken.
    let gone = |from: &str| {
        (before_fields.get(from).is_some() && after.get(from).is_none())
            || after.get(from).is_some_and(Value::is_null)
    };
    let copy = |args: &mut Value, from: &str, to: &str| {
        if gone(from) {
            if let Value::Object(map) = args {
                map.remove(to);
            }
        } else if let Some(v) = changed(from) {
            args[to] = v.clone();
        }
    };
    match name {
        "run_command" => {
            copy(&mut args, "command", "command");
            for key in ["background", "job_id", "stop", "timeout_secs"] {
                copy(&mut args, key, key);
            }
            Ok(args)
        }
        "read_file" => {
            copy(&mut args, "file_path", "path");
            copy(&mut args, "offset", "offset");
            copy(&mut args, "limit", "limit");
            Ok(args)
        }
        "spawn_agent" => {
            copy(&mut args, "prompt", "task");
            copy(&mut args, "subagent_type", "subagent_type");
            copy(&mut args, "description", "description");
            for key in ["isolation", "tasks"] {
                copy(&mut args, key, key);
            }
            copy(&mut args, "run_in_background", "background");
            // The tool reads Claude Code's spellings too: a field the hook
            // removed goes in both.
            for key in ["prompt", "run_in_background"] {
                if gone(key)
                    && let Value::Object(map) = &mut args
                {
                    map.remove(key);
                }
            }
            Ok(args)
        }
        _ if claude_name(name) == name => {
            if let (Value::Object(out), Value::Object(fields), Value::Object(was)) =
                (&mut args, &after, &before_fields)
            {
                for (key, value) in fields {
                    if was.get(key) != Some(value) {
                        out.insert(key.clone(), value.clone());
                    }
                }
                for key in was.keys() {
                    if !fields.contains_key(key) {
                        out.remove(key);
                    }
                }
                Ok(args)
            } else {
                Ok(after)
            }
        }
        _ => Err(format!(
            "a mod rewrote this {tool} call's input, which Omnix cannot map back onto its {name}; nothing ran"
        )),
    }
}

/// The permission verdict after every mod's `tool.check` hook
/// (`judge`).
pub struct Judged {
    pub decision: Decision,
    /// A hook asked with `decider: "person"` (Claude Code 2.1.304): the
    /// ask is named `person:<tool>`, no auto mode, rule or hook answers it
    /// in the person's place, and where nobody can be asked the call is
    /// refused with `reason`.
    pub person: bool,
    /// The asking hook's reason when a mod's ask decided (a person ask
    /// always has one, Omnix's sentence when the hook gave none).
    pub reason: Option<String>,
}

/// Every mod's `tool.check` hook over the engine's verdict `core`. A mod
/// only tightens: a deny stands, an ask stays an ask whatever a hook
/// allows, and a hook's deny or ask over the engine's allow takes effect.
/// An ask a mod added is named `mod:<tool>` and always asks. `e.isReadOnly`
/// is `true` when `reads` (`Rules::reads`), else absent, as Claude Code
/// leaves it.
pub fn judge(
    link: &Link,
    cwd: &Path,
    name: &str,
    input: &Value,
    core: Decision,
    reads: bool,
) -> Judged {
    let unchanged = |decision| Judged {
        decision,
        person: false,
        reason: None,
    };
    if !link.host.hooks("tool.check", &link.scope) {
        return unchanged(core);
    }
    let verdict = match &core {
        Decision::Allow => json!({"decision": "allow"}),
        Decision::Ask(_) => json!({"decision": "ask"}),
        Decision::Deny(reason) => json!({"decision": "deny", "reason": reason}),
    };
    let id = call_site().map(|s| s.id);
    let mut out = unchanged(core.clone());
    for (tool, claude_input) in claude_tool_inputs(name, input, cwd) {
        let mut e = json!({"tool": tool, "input": slashed(&claude_input)});
        if let Some(id) = &id {
            e["tool_use_id"] = json!(id);
        }
        if reads {
            e["isReadOnly"] = json!(true);
        }
        let answer = link
            .host
            .dispatch("tool.check", e, &link.scope, &mut |_| verdict.clone())
            .unwrap_or_else(|_| verdict.clone());
        let reason = answer["reason"].as_str().map(str::to_string);
        match answer["decision"].as_str() {
            Some("deny") => {
                if matches!(core, Decision::Deny(_)) {
                    return unchanged(core);
                }
                return unchanged(Decision::Deny(
                    reason.unwrap_or_else(|| "denied by a mod's tool.check hook".into()),
                ));
            }
            Some("ask")
                if answer["decider"] == "person" && !matches!(out.decision, Decision::Deny(_)) =>
            {
                out.decision = Decision::Ask(format!("person:{name}"));
                if !out.person {
                    out.person = true;
                    out.reason = Some(reason.unwrap_or_else(|| {
                        "a mod's tool.check hook asks a person to decide this call".into()
                    }));
                }
            }
            // An ask over the engine's deny (a deny rule, a mode that never
            // asks) keeps the deny; the asking mod's reason is kept for a
            // refusal to say why the call would have asked.
            Some("ask") if matches!(out.decision, Decision::Deny(_)) => {
                if out.reason.is_none() {
                    let person = answer["decider"] == "person";
                    out.person = person;
                    out.reason = reason.or_else(|| {
                        person.then(|| {
                            "a mod's tool.check hook asks a person to decide this call".into()
                        })
                    });
                }
            }
            Some("ask") if matches!(out.decision, Decision::Allow) => {
                out.decision = Decision::Ask(format!("mod:{name}"));
                out.reason = reason;
            }
            _ => {}
        }
    }
    out
}

/// The tools the mods registered (`$.tool.register`), offered to the own
/// loop's model behind the same gate as a plugin tool: the gate decides
/// first, then the call is raised as `tool.call` (`{tool:
/// "mcp__<mod>__<name>", tool_use_id, ...input}`) and the mod's hook on
/// it is the tool. A call no hook answers fails saying so.
pub struct ModTools(pub Option<Link>);

impl crate::model::ToolHandler for ModTools {
    fn specs(&self) -> Vec<crate::model::ToolSpec> {
        self.0.as_ref().map(|l| l.host.tools()).unwrap_or_default()
    }

    fn call(&self, name: &str, args: &Value) -> ToolOutcome {
        let unanswered = format!("no mod's tool.call hook answered {name}, so it did nothing");
        let Some(link) = &self.0 else {
            return ToolOutcome::Denied(unanswered);
        };
        let mut e = Map::new();
        e.insert("tool".into(), json!(name));
        e.insert(
            "tool_use_id".into(),
            json!(call_site().map(|s| s.id).unwrap_or_default()),
        );
        if let Value::Object(fields) = args {
            for (k, v) in fields {
                if !OWN.contains(&k.as_str()) {
                    e.insert(k.clone(), v.clone());
                }
            }
        }
        let answer = link.host.dispatch(
            "tool.call",
            Value::Object(e),
            &link.scope,
            &mut |_| json!({"deny": unanswered}),
        );
        outcome_of(answer, None)
    }
}

/// Whether `name` is a tool a mod registered, which `ModTools` raises
/// beneath the gate rather than above it.
fn registered(link: &Link, name: &str) -> bool {
    name.starts_with("mcp__") && link.host.tools().iter().any(|t| t.name == name)
}

/// A handler whose tools are offered as every mod's `tool.describe` hook
/// describes them (`{tool, description}` answering `{description}`), the
/// answer kept for the session; everything else is the inner handler's.
pub struct Described<'a> {
    pub inner: &'a dyn crate::model::ToolHandler,
    pub link: Link,
}

impl crate::model::ToolHandler for Described<'_> {
    fn specs(&self) -> Vec<crate::model::ToolSpec> {
        let mut specs = self.inner.specs();
        if self.link.host.hooks("tool.describe", &self.link.scope) {
            for spec in &mut specs {
                spec.description = self.link.host.describe_tool(
                    &self.link.scope,
                    claude_name(&spec.name),
                    &spec.description,
                );
            }
        }
        specs
    }

    fn call(&self, name: &str, args: &Value) -> ToolOutcome {
        self.inner.call(name, args)
    }

    fn reminders(&self) -> Vec<String> {
        self.inner.reminders()
    }

    fn compacted(&self) -> Vec<String> {
        self.inner.compacted()
    }

    fn hooks(&self) -> Option<&crate::conventions::hooks::Runner> {
        self.inner.hooks()
    }
}

/// `$.tool.call`'s input (`{tool, ...input}`, the tool's Claude Code or
/// Omnix name) as the Omnix tool and arguments it runs.
pub fn omnix_call(input: &Value) -> Result<(String, Value), String> {
    let tool = input["tool"].as_str().ok_or("$.tool.call needs a tool")?;
    let name = crate::conventions::permissions::canonical(tool).to_string();
    let mut args = input.as_object().cloned().unwrap_or_default();
    for key in OWN {
        args.remove(key);
    }
    let mut args = Value::Object(args);
    match name.as_str() {
        "read_file" => {
            if let Some(path) = args.get("file_path").cloned() {
                args["path"] = path;
            }
        }
        "spawn_agent" => {
            if let Some(task) = args.get("prompt").cloned() {
                args["task"] = task;
            }
            if let Some(bg) = args.get("run_in_background").cloned() {
                args["background"] = bg;
            }
        }
        "apply_patch" if args.get("patch").is_none() => {
            return Err(format!(
                "$.tool.call: {tool} runs as Omnix's apply_patch, which takes a `patch`"
            ));
        }
        _ => {}
    }
    Ok((name, args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unchanged_input_keeps_the_omnix_arguments() {
        let original = json!({"command": ["ls", "-la"], "timeout_secs": 5});
        let before = json!({"command": "ls -la"});
        let e = json!({"tool": "Bash", "tool_use_id": "t", "command": "ls -la"});
        assert_eq!(
            map_back("run_command", "Bash", &original, &before, &e).unwrap(),
            original
        );
    }

    #[test]
    fn a_command_rewrite_maps_back_and_a_patch_rewrite_is_refused() {
        let original = json!({"command": ["ls"], "timeout_secs": 5});
        let before = json!({"command": "ls"});
        let e = json!({"tool": "Bash", "tool_use_id": "t", "command": "pwd"});
        assert_eq!(
            map_back("run_command", "Bash", &original, &before, &e).unwrap(),
            json!({"command": "pwd", "timeout_secs": 5})
        );
        let before = json!({"file_path": "/w/a", "content": "x"});
        let e = json!({"tool": "Write", "tool_use_id": "t", "file_path": "/w/b", "content": "x"});
        assert!(map_back("apply_patch", "Write", &json!({"patch": ""}), &before, &e).is_err());
    }

    #[test]
    fn a_removed_spawn_field_is_gone_in_either_spelling() {
        // The tool also reads Claude Code's `prompt` and `run_in_background`.
        let original = json!({"prompt": "x", "run_in_background": true});
        let before = json!({"prompt": "x", "run_in_background": true});
        let e = json!({"tool": "Agent", "tool_use_id": "t", "prompt": "x"});
        assert_eq!(
            map_back("spawn_agent", "Agent", &original, &before, &e).unwrap(),
            json!({"prompt": "x"})
        );
    }

    #[test]
    fn a_read_or_bash_field_removed_by_a_hook_is_gone() {
        let original = json!({"path": "a", "offset": 3, "limit": 2});
        let before = json!({"file_path": "/w/a", "offset": 3, "limit": 2});
        let e = json!({"tool": "Read", "tool_use_id": "t", "file_path": "/w/a", "limit": null});
        assert_eq!(
            map_back("read_file", "Read", &original, &before, &e).unwrap(),
            json!({"path": "a"})
        );
        let original = json!({"command": ["sleep", "9"], "timeout_secs": 5});
        let before = json!({"command": "sleep 9", "timeout_secs": 5});
        let e = json!({"tool": "Bash", "tool_use_id": "t", "command": "sleep 9"});
        assert_eq!(
            map_back("run_command", "Bash", &original, &before, &e).unwrap(),
            json!({"command": ["sleep", "9"]})
        );
    }

    #[test]
    fn a_spawn_field_removed_by_a_hook_is_gone_as_a_null_one_is() {
        let original = json!({"task": "x", "isolation": "worktree", "tasks": [{"prompt": "a"}]});
        let before = json!({"prompt": "x", "isolation": "worktree", "tasks": [{"prompt": "a"}]});
        for e in [
            json!({"tool": "Agent", "tool_use_id": "t", "prompt": "x"}),
            json!({"tool": "Agent", "tool_use_id": "t", "prompt": "x", "isolation": null, "tasks": null}),
        ] {
            let args = map_back("spawn_agent", "Agent", &original, &before, &e).unwrap();
            // Gone from the call, so the spawn reads neither as given.
            assert_eq!(args, json!({"task": "x"}), "{e}");
        }
    }

    #[test]
    fn a_path_reaches_a_mod_in_forward_slashes_and_maps_back_unchanged() {
        let input = json!({"file_path": "C:\\w\\.env"});
        assert_eq!(slashed(&input), json!({"file_path": "C:/w/.env"}));
        let original = json!({"path": ".env"});
        let e = json!({"tool": "Read", "tool_use_id": "t", "file_path": "C:/w/.env"});
        assert_eq!(
            map_back("read_file", "Read", &original, &input, &e).unwrap(),
            original
        );
    }

    #[test]
    fn a_field_the_hook_did_not_change_keeps_the_tools_own_spelling() {
        // A read with a Windows path: the hook changes only the range.
        let input = json!({"file_path": "C:\\w\\a.txt"});
        let original = json!({"path": "C:\\w\\a.txt"});
        let e = json!({"tool": "Read", "tool_use_id": "t", "file_path": "C:/w/a.txt", "offset": 3});
        assert_eq!(
            map_back("read_file", "Read", &original, &input, &e).unwrap(),
            json!({"path": "C:\\w\\a.txt", "offset": 3})
        );
        // A UNC path on a tool with no Claude Code spelling: another field
        // rewritten, the path passed on as the mod saw it.
        let unc = json!({"path": "\\\\srv\\share\\x", "mode": "a"});
        let e = json!({"tool": "mcp__fs__open", "tool_use_id": "t", "path": "//srv/share/x", "mode": "b"});
        assert_eq!(
            map_back("mcp__fs__open", "mcp__fs__open", &unc, &unc, &e).unwrap(),
            json!({"path": "\\\\srv\\share\\x", "mode": "b"})
        );
        // A path the hook did rewrite is taken as written.
        let e = json!({"tool": "Read", "tool_use_id": "t", "file_path": "C:/w/b.txt"});
        assert_eq!(
            map_back("read_file", "Read", &original, &input, &e).unwrap(),
            json!({"path": "C:/w/b.txt"})
        );
    }

    #[test]
    fn a_hook_answer_becomes_the_outcome() {
        assert!(matches!(
            outcome_of(Ok(json!({"deny": "no"})), None),
            ToolOutcome::Denied(r) if r == "no"
        ));
        assert!(matches!(
            outcome_of(Ok(json!({"result": {"n": 1}})), None),
            ToolOutcome::Ok(v) if v == json!({"n": 1})
        ));
        let core = json!({"ref": "t", "result": "x", "text": "x", "isError": false});
        let kept = outcome_of(
            Ok(json!({"ref": "t", "result": "x", "text": "x", "isError": false, "extra": 1})),
            Some((ToolOutcome::Proposed("p".into()), core)),
        );
        assert!(matches!(kept, ToolOutcome::Proposed(id) if id == "p"));
    }
}

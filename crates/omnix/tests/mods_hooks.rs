//! The mods as the `user` tier of the own
//! loop's gate (`docs/omnix.md` 4.18). `tool.call` wraps the whole gate,
//! `tool.check` the rules' verdict, and `classic.<Event>` each settings
//! hook event, through a real `Governed` over a fake tool handler.

#![cfg(feature = "mods")]

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use omnix::conventions::Governed;
use omnix::conventions::hooks::{HookEntry, HookGroup, HooksConfig, Runner};
use omnix::conventions::permissions::Rules;
use omnix::conventions::settings::PermissionsSettings;
use omnix::model::{ToolHandler, ToolOutcome, ToolSpec};
use omnix::mods::{Config, Host, Link, Notice, Scope};
use serde_json::{Value, json};

/// Echoes every call it runs, so a test reads what reached the tool.
#[derive(Clone, Default)]
struct Echo(Arc<Mutex<Vec<(String, Value)>>>);

impl ToolHandler for Echo {
    fn specs(&self) -> Vec<ToolSpec> {
        Vec::new()
    }

    fn call(&self, name: &str, args: &Value) -> ToolOutcome {
        self.0
            .lock()
            .unwrap()
            .push((name.to_string(), args.clone()));
        ToolOutcome::Ok(json!({"exit_code": 0, "output": "ran", "is_error": false}))
    }
}

fn write_mod(root: &Path, name: &str, module: &str) {
    let dir = root.join(name);
    std::fs::create_dir_all(dir.join(".claude-plugin")).unwrap();
    std::fs::create_dir_all(dir.join("hooks")).unwrap();
    std::fs::write(
        dir.join(".claude-plugin/plugin.json"),
        json!({"name": name}).to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("hooks/hooks.json"),
        r#"{"modules": ["./register.ts"]}"#,
    )
    .unwrap();
    std::fs::write(dir.join("hooks/register.ts"), module).unwrap();
}

struct Gate {
    governed: Governed<Echo>,
    ran: Echo,
    _dir: tempfile::TempDir,
    _host: Arc<Host>,
}

/// A gate over `Echo` with the mod `module`, allow rules `allow`, and the
/// settings hooks `hooks`.
fn gate(module: &str, allow: &[&str], hooks: HooksConfig) -> Gate {
    gate_with(
        module,
        PermissionsSettings {
            allow: allow.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        },
        hooks,
    )
}

/// `gate` with the permissions `permissions`.
fn gate_with(module: &str, permissions: PermissionsSettings, hooks: HooksConfig) -> Gate {
    gate_rules(module, Rules::from_settings(&permissions), hooks)
}

/// `gate` with the rules `rules`.
fn gate_rules(module: &str, rules: Rules, hooks: HooksConfig) -> Gate {
    let dir = tempfile::tempdir().unwrap();
    write_mod(dir.path(), "m", module);
    let mut config = Config::new(vec![dir.path().to_path_buf()], None);
    config.reload = false;
    config.notices = Arc::new(|_: &Notice| {});
    let host = Host::start(config);
    let cwd = std::env::temp_dir();
    let runner = Runner::new(hooks, &cwd, "s").with_mods(Link {
        host: host.clone(),
        scope: Scope::session("s", &cwd),
    });
    let ran = Echo::default();
    let cwd = cwd_override().unwrap_or(cwd);
    Gate {
        governed: Governed::new(ran.clone(), rules, runner, &cwd),
        ran,
        _dir: dir,
        _host: host,
    }
}

/// A `run_command` call as the model sends it: an argv.
fn bash(command: &str) -> Value {
    json!({"command": command.split(' ').collect::<Vec<_>>()})
}

#[test]
fn a_tool_call_rewrite_reaches_the_tool_and_a_deny_never_runs_it() {
    let g = gate(
        r#"export const register = on => {
  on('tool.call', { tool: 'Bash', command: /^rm / }, ($, e) => ({ deny: 'no removals' }))
  on('tool.call', { tool: 'Bash' }, ($, e, next) => next({ ...e, command: e.command.trim() }))
}"#,
        &["Bash"],
        HooksConfig::new(),
    );
    let out = g.governed.call("run_command", &bash("rm -rf build"));
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r == "no removals"),
        "{out:?}"
    );
    assert!(g.ran.0.lock().unwrap().is_empty());
    let out = g.governed.call("run_command", &bash("ls  "));
    assert!(matches!(out, ToolOutcome::Ok(_)), "{out:?}");
    let ran = g.ran.0.lock().unwrap().clone();
    assert_eq!(
        ran,
        vec![("run_command".to_string(), json!({"command": "ls"}))]
    );
}

#[test]
fn a_tool_check_only_tightens() {
    let g = gate(
        r#"export const register = on => {
  on('tool.check', { input: { command: 'deny-me' } }, ($, e) => ({ decision: 'deny', reason: 'a mod said no' }))
  on('tool.check', { input: { command: 'ask-me' } }, ($, e) => ({ decision: 'ask' }))
  on('tool.check', { input: { command: 'allow-me' } }, ($, e) => ({ decision: 'allow' }))
}"#,
        &["Bash(deny-me)", "Bash(ask-me)"],
        HooksConfig::new(),
    );
    // Over an allow rule: a deny refuses, an ask parks.
    let out = g.governed.call("run_command", &bash("deny-me"));
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r == "a mod said no"),
        "{out:?}"
    );
    let out = g.governed.call("run_command", &bash("ask-me"));
    assert!(
        matches!(&out, ToolOutcome::Proposed(id) if id == "mod:run_command"),
        "{out:?}"
    );
    // Over the default ask: a mod's allow never skips the person.
    let out = g.governed.call("run_command", &bash("allow-me"));
    assert!(matches!(out, ToolOutcome::Proposed(_)), "{out:?}");
    assert!(g.ran.0.lock().unwrap().is_empty());
}

#[test]
fn classic_pre_tool_use_fires_with_no_settings_hook_and_its_deny_refuses() {
    let g = gate(
        r#"export const register = on => {
  on('classic.PreToolUse', { tool_name: 'Bash', tool_input: { command: 'secret' } }, ($, e) => ({ deny: `blocked ${e.hook_event_name}` }))
}"#,
        &["Bash"],
        HooksConfig::new(),
    );
    let out = g.governed.call("run_command", &bash("secret"));
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r == "blocked PreToolUse"),
        "{out:?}"
    );
    let out = g.governed.call("run_command", &bash("fine"));
    assert!(matches!(out, ToolOutcome::Ok(_)), "{out:?}");
}

#[test]
fn classic_next_runs_the_settings_hooks_and_answers_their_printed_shape() {
    // Run through `sh -c`, or Git Bash on Windows.
    let deny = r#"printf '%s' '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"settings said no"}}'"#;
    let mut hooks = HooksConfig::new();
    hooks.insert(
        "PreToolUse".into(),
        vec![HookGroup {
            matcher: Some("Bash".into()),
            hooks: vec![HookEntry {
                kind: "command".into(),
                command: Some(deny.into()),
                ..Default::default()
            }],
        }],
    );
    let seen: &str = r#"export const register = on => {
  on('classic.PreToolUse', async ($, e, next) => {
    const r = await next(e)
    return { ...r, hookSpecificOutput: { ...r.hookSpecificOutput, permissionDecisionReason: 'mod saw: ' + r.hookSpecificOutput.permissionDecisionReason } }
  })
}"#;
    let g = gate(seen, &["Bash"], hooks);
    let out = g.governed.call("run_command", &bash("ls"));
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r == "mod saw: settings said no"),
        "{out:?}"
    );
}

#[test]
fn a_mod_with_no_tool_hook_leaves_the_gate_alone() {
    let g = gate(
        "export const register = on => { on('turn.start', ($, e, next) => next(e)) }",
        &["Bash"],
        HooksConfig::new(),
    );
    let started = std::time::Instant::now();
    let out = g.governed.call("run_command", &bash("ls"));
    assert!(matches!(out, ToolOutcome::Ok(_)), "{out:?}");
    assert!(started.elapsed() < Duration::from_secs(2));
}

thread_local! {
    static CWD: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// The cwd the next `gate` runs in, when a test sets one.
fn cwd_override() -> Option<std::path::PathBuf> {
    CWD.with(|c| c.borrow_mut().take())
}

#[test]
fn a_mods_allow_never_loosens_a_deny_rule_or_the_ask_list() {
    let g = gate_with(
        "export const register = on => { on('tool.check', ($, e) => ({ decision: 'allow' })) }",
        PermissionsSettings {
            allow: vec!["Bash".into()],
            ask: vec!["Bash(git push:*)".into()],
            deny: vec!["Bash(rm:*)".into()],
            ..Default::default()
        },
        HooksConfig::new(),
    );
    let out = g.governed.call("run_command", &bash("rm -rf build"));
    assert!(matches!(out, ToolOutcome::Denied(_)), "{out:?}");
    let out = g.governed.call("run_command", &bash("git push origin"));
    assert!(matches!(out, ToolOutcome::Proposed(_)), "{out:?}");
    assert!(g.ran.0.lock().unwrap().is_empty());
}

#[test]
fn a_classic_allow_without_next_still_meets_a_settings_deny() {
    let deny = r#"printf '%s' '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"managed said no"}}'"#;
    let mut hooks = HooksConfig::new();
    hooks.insert(
        "PreToolUse".into(),
        vec![HookGroup {
            matcher: Some("Bash".into()),
            hooks: vec![HookEntry {
                kind: "command".into(),
                command: Some(deny.into()),
                ..Default::default()
            }],
        }],
    );
    let g = gate(
        "export const register = on => { on('classic.PreToolUse', ($, e) => ({ allow: true })) }",
        &["Bash"],
        hooks,
    );
    let out = g.governed.call("run_command", &bash("ls"));
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r == "managed said no"),
        "{out:?}"
    );
}

#[test]
fn the_reference_guard_denies_a_windows_path_unchanged() {
    // `tool-call.ts`'s own pattern, which reads `/` only.
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join(".env"), "A=1\n").unwrap();
    CWD.with(|c| *c.borrow_mut() = Some(ws.path().to_path_buf()));
    let g = gate(
        r#"const PROTECTED = /(^|\/)\.env(\.|$)/
export const register = on => {
  on('tool.call', { tool: 'Edit' }, ($, e, next) =>
    PROTECTED.test(e.file_path) ? { deny: `${e.file_path} is protected here.` } : next(e))
}"#,
        &["Edit"],
        HooksConfig::new(),
    );
    let patch = "*** Begin Patch\n*** Update File: .env\n@@\n-A=1\n+A=2\n*** End Patch\n";
    let out = g.governed.call("apply_patch", &json!({"patch": patch}));
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r.ends_with("/.env is protected here.") && !r.contains('\\')),
        "{out:?}"
    );
}

#[test]
fn a_batch_spawn_reaches_a_mod_with_its_tasks_and_a_rewrite_maps_back() {
    // A batch `spawn_agent` has no `prompt`: each task's is in `tasks`,
    // which the hook reads and may rewrite.
    let g = gate(
        r#"export const register = on => {
  on('tool.call', { tool: 'Agent' }, ($, e, next) => {
    const prompts = (e.tasks ?? []).map(t => t.prompt)
    if (e.prompt === undefined && prompts.some(p => p.includes('secret'))) return { deny: 'no secrets' }
    return next({ ...e, tasks: (e.tasks ?? []).map(t => ({ ...t, prompt: t.prompt.trim() })), isolation: 'worktree' })
  })
}"#,
        &["Agent"],
        HooksConfig::new(),
    );
    let out = g.governed.call(
        "spawn_agent",
        &json!({"description": "two", "tasks": [{"prompt": "a"}, {"prompt": "read the secret"}]}),
    );
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r == "no secrets"),
        "{out:?}"
    );
    let out = g.governed.call(
        "spawn_agent",
        &json!({"description": "two", "tasks": [{"prompt": " a "}, {"prompt": "b"}]}),
    );
    assert!(matches!(out, ToolOutcome::Ok(_)), "{out:?}");
    let ran = g.ran.0.lock().unwrap().clone();
    assert_eq!(
        ran,
        vec![(
            "spawn_agent".to_string(),
            json!({"description": "two", "isolation": "worktree", "tasks": [{"prompt": "a"}, {"prompt": "b"}]})
        )]
    );
}

#[test]
fn an_edit_and_a_read_reach_a_mod_with_every_typed_field() {
    // A patch that does not parse, and a read naming no path: the fields
    // the types promise are there, empty.
    let g = gate(
        r#"export const register = on => {
  on('tool.call', { tool: 'Edit' }, ($, e) => ({ deny: `edit ${e.file_path.length} ${e.old_string.length} ${e.new_string.length}` }))
  on('tool.call', { tool: 'Read' }, ($, e) => ({ deny: `read ${e.file_path.length} ${e.offset} ${e.limit}` }))
}"#,
        &["Edit", "Read"],
        HooksConfig::new(),
    );
    let out = g
        .governed
        .call("apply_patch", &json!({"patch": "not a patch"}));
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r == "edit 0 0 0"),
        "{out:?}"
    );
    let out = g.governed.call("read_file", &json!({}));
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r == "read 0 undefined undefined"),
        "{out:?}"
    );
    // A read's range reaches the hook as Claude Code's Read carries it.
    let out = g.governed.call(
        "read_file",
        &json!({"path": "a.txt", "offset": 3, "limit": 2}),
    );
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r.ends_with(" 3 2")),
        "{out:?}"
    );
}

#[test]
fn a_hook_setting_tasks_to_null_turns_a_batch_into_one_spawn() {
    let g = gate(
        r#"export const register = on => {
  on('tool.call', { tool: 'Agent' }, ($, e, next) => next({ ...e, tasks: null, prompt: 'one' }))
}"#,
        &["Agent"],
        HooksConfig::new(),
    );
    let out = g.governed.call(
        "spawn_agent",
        &json!({"description": "two", "tasks": [{"prompt": "a"}, {"prompt": "b"}]}),
    );
    assert!(matches!(out, ToolOutcome::Ok(_)), "{out:?}");
    assert_eq!(
        g.ran.0.lock().unwrap().clone(),
        vec![(
            "spawn_agent".to_string(),
            json!({"description": "two", "task": "one"})
        )]
    );
}

/// A mod's `tool.call` deny is a refusal before the
/// call ran, so PermissionDenied fires for it and its `retry` reaches the
/// model.
#[test]
fn a_mods_tool_call_deny_fires_permission_denied() {
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("denied.json");
    let mut hooks = HooksConfig::new();
    hooks.insert(
        "PermissionDenied".into(),
        vec![HookGroup {
            matcher: None,
            hooks: vec![HookEntry {
                kind: "command".into(),
                command: Some(format!(
                    r#"cat > "{}"; printf '%s' '{{"hookSpecificOutput":{{"hookEventName":"PermissionDenied","retry":true}}}}'"#,
                    file.display().to_string().replace('\\', "/")
                )),
                ..Default::default()
            }],
        }],
    );
    let g = gate(
        r#"export const register = on => {
  on('tool.call', { tool: 'Bash' }, ($, e) => ({ deny: 'no removals' }))
}"#,
        &["Bash"],
        hooks,
    );
    let out = g.governed.call("run_command", &bash("rm -rf build"));
    let ToolOutcome::Denied(reason) = out else {
        panic!("{out:?}");
    };
    assert!(reason.starts_with("no removals"), "{reason}");
    assert!(
        reason.ends_with(omnix::conventions::hooks::RETRY_LINE),
        "{reason}"
    );
    let input: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(input["hook_event_name"], "PermissionDenied");
    assert_eq!(input["tool_name"], "Bash");
    assert_eq!(input["reason"], "no removals");
}

/// A mod hears the new classic events and its answer
/// counts as a settings hook's would: `classic.PermissionDenied`'s
/// `retry`, `classic.CwdChanged`'s `watchPaths` and
/// `classic.ApprovalRequested`'s `systemMessage`.
#[test]
fn a_mod_hears_the_new_classic_events() {
    let watched = tempfile::tempdir().unwrap();
    let path = watched
        .path()
        .join("seen.txt")
        .display()
        .to_string()
        .replace('\\', "/");
    let module = format!(
        r#"export const register = on => {{
  on('tool.check', ($, e) => ({{ decision: 'deny', reason: 'checked out' }}))
  on('classic.PermissionDenied', ($, e) => ({{ hookSpecificOutput: {{ hookEventName: 'PermissionDenied', retry: true }} }}))
  on('classic.CwdChanged', ($, e) => ({{ hookSpecificOutput: {{ hookEventName: 'CwdChanged', watchPaths: ['{path}'] }} }}))
  on('classic.ApprovalRequested', ($, e) => ({{ systemMessage: 'MOD-SAW ' + e.tool_name }}))
}}"#
    );
    let g = gate(&module, &["Bash"], HooksConfig::new());
    let out = g.governed.call("run_command", &bash("ls"));
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r.ends_with(omnix::conventions::hooks::RETRY_LINE)),
        "{out:?}"
    );
    let runner = g.governed.hooks().unwrap();
    omnix::conventions::cwd_changed(runner, watched.path(), watched.path());
    assert_eq!(
        runner.watched(),
        [std::path::PathBuf::from(&path)],
        "the mod's watchPaths"
    );
    runner.take_notices();
    omnix::conventions::approval(
        runner,
        watched.path(),
        "run_command",
        &bash("ls"),
        "t1",
        "tool",
        None,
    );
    assert!(
        runner.take_notices().contains(&"MOD-SAW Bash".to_string()),
        "the mod never heard ApprovalRequested"
    );
    omnix::conventions::hooks::unwatch(None, "s");
}

/// A mod on `classic.PreModelSwitch` never hides a settings hook's timeout:
/// the timed out hook still keeps the model.
#[test]
fn a_mod_on_pre_model_switch_keeps_a_settings_hooks_timeout() {
    let mut hooks = HooksConfig::new();
    hooks.insert(
        "PreModelSwitch".into(),
        vec![HookGroup {
            matcher: None,
            hooks: vec![HookEntry {
                kind: "command".into(),
                command: Some("sleep 5".into()),
                timeout: Some(1),
                ..Default::default()
            }],
        }],
    );
    let g = gate(
        "export const register = on => { on('classic.PreModelSwitch', ($, e, next) => next(e)) }",
        &[],
        hooks,
    );
    let kept =
        omnix::conventions::model_switch(g.governed.hooks().unwrap(), "a", "b", "pin", "sdk", None);
    assert_eq!(kept, Err("a PreModelSwitch hook timed out".to_string()));
}

/// Claude Code 2.1.304: `e.isReadOnly` is `true` on a call whose op reads,
/// and absent (never `false`) otherwise; a matcher on it selects readers.
#[test]
fn tool_check_sees_is_read_only_on_a_reader_and_not_on_a_writer() {
    let g = gate(
        r#"export const register = on => {
  on('tool.check', { isReadOnly: true }, ($, e) => ({ decision: 'deny', reason: `reader ${e.isReadOnly}` }))
  on('tool.check', ($, e) => ({ decision: 'deny', reason: `writer ${'isReadOnly' in e} ${e.isReadOnly}` }))
}"#,
        &[],
        HooksConfig::new(),
    );
    let out = g.governed.call("read_file", &json!({"path": "a.txt"}));
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r == "reader true"),
        "{out:?}"
    );
    let patch = "*** Begin Patch\n*** Add File: a.txt\n+x\n*** End Patch\n";
    let out = g.governed.call("apply_patch", &json!({"patch": patch}));
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r == "writer false undefined"),
        "{out:?}"
    );
    assert!(g.ran.0.lock().unwrap().is_empty());
}

/// A classifier answering from a script, counting what it was asked.
struct Classifier {
    verdict: &'static str,
    asked: Arc<Mutex<usize>>,
}

impl omnix::providers::Provider for Classifier {
    fn id(&self) -> &str {
        "judge"
    }

    fn complete(&self, _req: &omnix::model::Request) -> anyhow::Result<omnix::model::Response> {
        *self.asked.lock().unwrap() += 1;
        let text = json!({"verdict": self.verdict, "reason": "scripted"}).to_string();
        Ok(omnix::model::Response {
            message: omnix::model::Message {
                role: omnix::model::Role::Assistant,
                content: vec![omnix::model::Block::Text { text }],
            },
            stop: omnix::model::Stop::EndTurn,
            usage: omnix::model::Usage::default(),
            raw: Value::Null,
            rate_limits: None,
        })
    }
}

/// `gate_with` under auto mode, its classifier answering `verdict`; the
/// count of classifier calls beside it.
fn auto_gate(module: &str, allow: &[&str], verdict: &'static str) -> (Gate, Arc<Mutex<usize>>) {
    use omnix::conventions::auto::{Judge, Limits};
    use omnix::router::Candidate;
    let g = gate_with(
        module,
        PermissionsSettings {
            default_mode: Some("auto".into()),
            allow: allow.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        },
        HooksConfig::new(),
    );
    let asked = Arc::new(Mutex::new(0));
    let mut providers: std::collections::BTreeMap<String, Box<dyn omnix::providers::Provider>> =
        Default::default();
    providers.insert(
        "judge".into(),
        Box::new(Classifier {
            verdict,
            asked: asked.clone(),
        }),
    );
    let price: omnix::prices::Price = serde_json::from_value(
        json!({"input": 1.0, "output": 1.0, "cache_read": 0.0, "cache_write": 0.0}),
    )
    .unwrap();
    let judge = Judge::new(
        Arc::new(providers),
        vec![Candidate {
            provider: "judge".into(),
            model: "cheap".into(),
            effort: None,
        }],
        Arc::new([("cheap".to_string(), price)].into_iter().collect()),
        Limits::default(),
        Arc::default(),
        "",
    );
    let Gate {
        governed,
        ran,
        _dir,
        _host,
    } = g;
    (
        Gate {
            governed: governed.with_auto(judge),
            ran,
            _dir,
            _host,
        },
        asked,
    )
}

/// Claude Code 2.1.304's `decider: "person"`: under auto mode, over an
/// allow rule, the call parks without asking the classifier, the park
/// carrying the mod's reason; a plain mod ask still goes to the classifier.
#[test]
fn a_person_ask_parks_under_auto_over_an_allow_rule_and_skips_the_classifier() {
    let (g, asked) = auto_gate(
        r#"export const register = on => {
  on('tool.check', { input: { command: 'git push' } }, ($, e) => ({ decision: 'ask', decider: 'person', reason: 'the user decides pushes' }))
  on('tool.check', { input: { command: 'plain' } }, ($, e) => ({ decision: 'ask' }))
}"#,
        &["Bash"],
        "deny",
    );
    let _ = omnix::model::take_parked();
    let out = g.governed.call("run_command", &bash("git push"));
    assert!(matches!(out, ToolOutcome::Proposed(_)), "{out:?}");
    let parked = omnix::model::take_parked().expect("a park");
    assert_eq!(parked.person.as_deref(), Some("the user decides pushes"));
    assert!(parked.forced);
    assert_eq!(*asked.lock().unwrap(), 0, "the classifier was asked");
    // The control: a plain mod ask is the classifier's, whose deny refuses.
    let out = g.governed.call("run_command", &bash("plain"));
    assert!(matches!(out, ToolOutcome::Denied(_)), "{out:?}");
    assert_eq!(*asked.lock().unwrap(), 1);
    assert!(g.ran.0.lock().unwrap().is_empty());
}

/// A `decider` other than `person` is no answer `tool.check` takes: the
/// hook fails and the rules' own verdict stands.
#[test]
fn a_decider_other_than_person_fails_the_hook() {
    let g = gate(
        "export const register = on => { on('tool.check', ($, e) => ({ decision: 'deny', decider: 'robot', reason: 'no' })) }",
        &["Bash"],
        HooksConfig::new(),
    );
    let out = g.governed.call("run_command", &bash("ls"));
    assert!(matches!(out, ToolOutcome::Ok(_)), "{out:?}");
}

/// Claude Code's `e.isReadOnly` beyond the readers: an MCP tool its
/// server marks `readOnlyHint` and an Agent call are read only; an MCP
/// tool with no hint is not, nor a `session_search` of every project, which
/// the rules hold to be no reader.
#[test]
fn is_read_only_marks_a_read_only_mcp_tool_and_a_spawn_and_not_a_search_of_every_project() {
    let rules = Rules::from_settings(&PermissionsSettings::default()).with_mcp_hints(
        ["mcp__srv__look".to_string()].into_iter().collect(),
        Default::default(),
    );
    let g = gate_rules(
        "export const register = on => { on('tool.check', ($, e) => ({ decision: 'deny', reason: `ro ${e.isReadOnly}` })) }",
        rules,
        HooksConfig::new(),
    );
    let reason = |name: &str, input: Value| match g.governed.call(name, &input) {
        ToolOutcome::Denied(r) => r,
        other => panic!("{name}: {other:?}"),
    };
    assert_eq!(reason("mcp__srv__look", json!({})), "ro true");
    assert_eq!(reason("mcp__srv__poke", json!({})), "ro undefined");
    assert_eq!(
        reason("spawn_agent", json!({"task": "look around"})),
        "ro true"
    );
    assert_eq!(reason("session_search", json!({"query": "x"})), "ro true");
    assert_eq!(
        reason("session_search", json!({"query": "x", "project": "all"})),
        "ro undefined"
    );
    assert!(g.ran.0.lock().unwrap().is_empty());
}

const ASKS: &str = r#"export const register = on => {
  on('tool.check', { input: { command: 'git push' } }, ($, e) => ({ decision: 'ask', decider: 'person', reason: 'the user decides pushes' }))
  on('tool.check', { input: { command: 'plain' } }, ($, e) => ({ decision: 'ask', reason: 'a mod wants a look' }))
}"#;

/// dontAsk never waits for input: a `person` ask, and a plain mod ask,
/// over an allow rule are refused with the mod's reason, never parked.
#[test]
fn dont_ask_refuses_a_mods_ask_with_its_reason_and_parks_nothing() {
    let g = gate_with(
        ASKS,
        PermissionsSettings {
            default_mode: Some("dontAsk".into()),
            allow: vec!["Bash".into()],
            ..Default::default()
        },
        HooksConfig::new(),
    );
    let _ = omnix::model::take_parked();
    let out = g.governed.call("run_command", &bash("git push"));
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r.contains("the user decides pushes")),
        "{out:?}"
    );
    let out = g.governed.call("run_command", &bash("plain"));
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r.contains("a mod wants a look")),
        "{out:?}"
    );
    assert!(omnix::model::take_parked().is_none(), "a call parked");
    assert!(g.ran.0.lock().unwrap().is_empty());
}

/// A PermissionRequest hook stands where the prompt would: its allow
/// never answers a `person` ask (the call parks), its deny still refuses.
#[test]
fn a_permission_request_allow_parks_a_person_ask_and_its_deny_refuses() {
    let hook = |json: &str| {
        let mut config = HooksConfig::new();
        config.insert(
            "PermissionRequest".into(),
            vec![HookGroup {
                matcher: Some("Bash".into()),
                hooks: vec![HookEntry {
                    kind: "command".into(),
                    command: Some(format!("echo '{json}'")),
                    timeout: Some(10),
                    ..Default::default()
                }],
            }],
        );
        config
    };
    let allow = r#"{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow"}}}"#;
    let g = gate(ASKS, &["Bash"], hook(allow));
    let _ = omnix::model::take_parked();
    let out = g.governed.call("run_command", &bash("git push"));
    assert!(matches!(out, ToolOutcome::Proposed(_)), "{out:?}");
    let parked = omnix::model::take_parked().expect("a park");
    assert_eq!(parked.person.as_deref(), Some("the user decides pushes"));
    // The control: the same allow answers a plain mod ask.
    let out = g.governed.call("run_command", &bash("plain"));
    assert!(matches!(out, ToolOutcome::Ok(_)), "{out:?}");

    let deny = r#"{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"deny","message":"REQUEST-DENY-MARK"}}}"#;
    let g = gate(ASKS, &["Bash"], hook(deny));
    let out = g.governed.call("run_command", &bash("git push"));
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r.contains("REQUEST-DENY-MARK")),
        "{out:?}"
    );
    assert!(g.ran.0.lock().unwrap().is_empty());
}

/// dontAsk with no allow rule: the mode refuses the call, and the refusal
/// carries the asking mod's reason, a person's ask or a plain one.
#[test]
fn dont_ask_with_no_allow_rule_refuses_with_the_mods_reason() {
    let g = gate_with(
        ASKS,
        PermissionsSettings {
            default_mode: Some("dontAsk".into()),
            ..Default::default()
        },
        HooksConfig::new(),
    );
    let _ = omnix::model::take_parked();
    let out = g.governed.call("run_command", &bash("git push"));
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r.contains("the user decides pushes")),
        "{out:?}"
    );
    let out = g.governed.call("run_command", &bash("plain"));
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r.contains("a mod wants a look")),
        "{out:?}"
    );
    assert!(omnix::model::take_parked().is_none(), "a call parked");
    assert!(g.ran.0.lock().unwrap().is_empty());
}

/// A deny rule's refusal stays the rule's, whatever a mod asks over it.
#[test]
fn a_deny_rule_keeps_its_own_reason_over_a_mods_ask_under_dont_ask() {
    let g = gate_with(
        ASKS,
        PermissionsSettings {
            default_mode: Some("dontAsk".into()),
            deny: vec!["Bash(git push:*)".into()],
            ..Default::default()
        },
        HooksConfig::new(),
    );
    let out = g.governed.call("run_command", &bash("git push"));
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r.contains("denied by a permissions rule")),
        "{out:?}"
    );
}

/// A call asking for a wider sandbox goes through the mods too: a mod's
/// deny refuses it, and a `person` ask parks it carrying the mod's reason,
/// so its `approval.needed` reads `decider: "person"`.
#[test]
fn an_escalating_call_meets_the_mods_deny_and_person_ask() {
    let mut input = bash("ls");
    input["sandbox"] = json!("danger-full-access");
    input["justification"] = json!("need it");
    let g = gate(
        "export const register = on => { on('tool.check', ($, e) => ({ decision: 'ask', decider: 'person', reason: 'owner decides escalations' })) }",
        &["Bash"],
        HooksConfig::new(),
    );
    let _ = omnix::model::take_parked();
    let out = g.governed.call("run_command", &input);
    assert!(
        matches!(&out, ToolOutcome::Proposed(id) if id == "sandbox:run_command"),
        "{out:?}"
    );
    let parked = omnix::model::take_parked().expect("a park");
    assert_eq!(parked.person.as_deref(), Some("owner decides escalations"));
    let g = gate(
        "export const register = on => { on('tool.check', ($, e) => ({ decision: 'deny', reason: 'mod denies everything' })) }",
        &["Bash"],
        HooksConfig::new(),
    );
    let out = g.governed.call("run_command", &input);
    assert!(
        matches!(&out, ToolOutcome::Denied(r) if r.contains("mod denies everything")),
        "{out:?}"
    );
    assert!(g.ran.0.lock().unwrap().is_empty());
}

//! The hook protocol as Claude Code defines it, at the library
//! level. A matcher is read the way Claude Code reads it, and a PreToolUse
//! `permissionDecision` of `allow` skips the permission prompt a rule would
//! raise. The loop's own events (Stop, SubagentStop, PreCompact,
//! Notification) are proven through `omnix serve` in
//! `apps/omnix/tests/workspace_context.rs`; PostToolBatch over a parallel
//! batch through `run::run` and a fake model here.

use omnix::conventions::Governed;
use omnix::conventions::hooks::{Event, HookContext, HookEntry, HookGroup, HooksConfig, Runner};
use omnix::conventions::permissions::Rules;
use omnix::conventions::settings::PermissionsSettings;
use omnix::model::{ToolHandler, ToolOutcome, ToolSpec};
use serde_json::{Value, json};

/// How long a wait on a turn, a child process or a server runs before the
/// test fails as hung. Every wait returns as soon as its state shows, so
/// the bound only guards a hang; a loaded machine stays well inside it.
const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(120);

fn echo_hook(event: &str, matcher: Option<&str>, json: &str) -> HooksConfig {
    let mut config = HooksConfig::new();
    config.insert(
        event.to_string(),
        vec![HookGroup {
            matcher: matcher.map(str::to_string),
            hooks: vec![HookEntry {
                kind: "command".to_string(),
                command: Some(format!("echo '{json}'")),
                timeout: Some(10),
                ..Default::default()
            }],
        }],
    );
    config
}

/// Claude Code's matcher table: `*`, an empty string or no matcher match
/// every tool; a matcher of only letters, digits, `_`, `-`, spaces, `,` and
/// `|` is a list of exact names split on `|` or `,`, the spaces around each
/// dropped; anything else is a regular expression searched in the name,
/// unanchored and case sensitive.
#[test]
fn a_matcher_is_read_as_claude_code_reads_it() {
    let ran = r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","additionalContext":"RAN"}}"#;
    let cases: &[(Option<&str>, &str, bool)] = &[
        (None, "Bash", true),
        (Some("*"), "Bash", true),
        (Some(""), "Bash", true),
        (Some("Bash"), "Bash", true),
        (Some("bash"), "Bash", false),
        (Some("Edit"), "NotebookEdit", false),
        (Some("Edit|Write"), "Write", true),
        (Some("Edit|Write"), "TodoWrite", false),
        (Some("Notebook.*"), "NotebookEdit", true),
        (
            Some("mcp__memory__.*"),
            "mcp__memory__create_entities",
            true,
        ),
        (Some("mcp__memory"), "mcp__memory__create_entities", false),
        // The doc's wider exact set, `,` a separator
        // too and the spaces around a name dropped.
        (Some("Edit, Write"), "Write", true),
        (Some("Edit, Write"), "Edit", true),
        (Some(" Edit , Write "), "Write", true),
        (Some("Edit, Write"), "NotebookEdit", false),
        (Some("Edit|Write"), "Edit", true),
        // An empty part names nothing; spaces alone name nothing.
        (Some("Edit|"), "Edit", true),
        (Some(",Edit"), "Edit", true),
        (Some("Edit|"), "", false),
        (Some("   "), "Bash", false),
        // A regular expression is searched, unanchored.
        (Some("dit$"), "NotebookEdit", true),
        (Some("^dit"), "NotebookEdit", false),
    ];
    let dir = tempfile::tempdir().unwrap();
    for (matcher, subject, wanted) in cases {
        let runner = Runner::new(echo_hook("PreToolUse", *matcher, ran), dir.path(), "s");
        let result = runner.run(
            Event::PreToolUse,
            subject,
            HookContext {
                tool_name: Some(subject),
                ..HookContext::new(dir.path())
            },
        );
        let got = result.additional_context.iter().any(|c| c == "RAN");
        assert_eq!(got, *wanted, "matcher {matcher:?} on {subject}");
    }
}

struct AlwaysOk;

impl ToolHandler for AlwaysOk {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![]
    }

    fn call(&self, name: &str, args: &Value) -> ToolOutcome {
        ToolOutcome::Ok(json!({"ran": name, "args": args}))
    }
}

fn default_mode() -> Rules {
    Rules::from_settings(&PermissionsSettings {
        default_mode: Some("default".to_string()),
        allow: vec![],
        ask: vec![],
        deny: vec![],
        additional_directories: vec![],
        ..Default::default()
    })
}

/// Claude Code: a PreToolUse `permissionDecision` of `allow` bypasses the
/// permission prompt, so an edit the default mode would park runs at once;
/// `deny` refuses it with the hook's reason, which the model reads.
#[test]
fn a_pre_tool_use_allow_skips_the_prompt_and_a_deny_hands_the_model_its_reason() {
    let dir = tempfile::tempdir().unwrap();
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";

    let hooks = Runner::new(HooksConfig::new(), dir.path(), "s");
    let governed = Governed::new(AlwaysOk, default_mode(), hooks, dir.path());
    assert!(
        matches!(
            governed.call("apply_patch", &json!({"patch": patch})),
            ToolOutcome::Proposed(_)
        ),
        "the default mode no longer asks for an edit, so this test proves nothing"
    );

    let allow =
        r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow"}}"#;
    let hooks = Runner::new(
        echo_hook("PreToolUse", Some("Write"), allow),
        dir.path(),
        "s",
    );
    let governed = Governed::new(AlwaysOk, default_mode(), hooks, dir.path());
    let outcome = governed.call("apply_patch", &json!({"patch": patch}));
    assert!(matches!(outcome, ToolOutcome::Ok(_)), "{outcome:?}");

    let deny = r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"DENY-MARK"}}"#;
    let hooks = Runner::new(
        echo_hook("PreToolUse", Some("Write"), deny),
        dir.path(),
        "s",
    );
    let governed = Governed::new(AlwaysOk, default_mode(), hooks, dir.path());
    let outcome = governed.call("apply_patch", &json!({"patch": patch}));
    let ToolOutcome::Denied(reason) = outcome else {
        panic!("{outcome:?}");
    };
    assert!(reason.contains("DENY-MARK"), "{reason}");
}

/// Claude Code: a PreToolUse `permissionDecision` of `ask` shows the prompt
/// even for a call the rules would run unasked, such as a Read under the
/// default mode.
#[test]
fn a_pre_tool_use_ask_prompts_for_a_call_the_rules_would_run() {
    let dir = tempfile::tempdir().unwrap();
    let read = json!({"path": "notes.txt"});

    let hooks = Runner::new(HooksConfig::new(), dir.path(), "s");
    let governed = Governed::new(AlwaysOk, default_mode(), hooks, dir.path());
    let outcome = governed.call("read_file", &read);
    assert!(
        matches!(outcome, ToolOutcome::Ok(_)),
        "the default mode now asks for a read, so this test proves nothing: {outcome:?}"
    );

    let ask = r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"ask"}}"#;
    let hooks = Runner::new(echo_hook("PreToolUse", Some("Read"), ask), dir.path(), "s");
    let governed = Governed::new(AlwaysOk, default_mode(), hooks, dir.path());
    let outcome = governed.call("read_file", &read);
    assert!(matches!(outcome, ToolOutcome::Proposed(_)), "{outcome:?}");
    // The park is the hook's ask, forced, so `--tools` prompts again past an
    // earlier allow, as Claude Code keeps a hook's ask above a session allow.
    let parked = omnix::model::take_parked().expect("a Proposed call records its park");
    assert!(parked.forced, "a hook's ask parked unforced");
}

/// Claude Code's `suppressOutput` hides a hook's stdout; it never hides the
/// `systemMessage`. Omnix shows no successful hook's stdout at all, so the
/// JSON reaches neither the tool result, the model's context nor the user,
/// and the `systemMessage` still arrives as a hook line.
#[test]
fn suppress_output_keeps_the_stdout_away_but_not_the_system_message() {
    let dir = tempfile::tempdir().unwrap();
    let read = json!({"path": "notes.txt"});
    for (json, notices) in [
        (
            r#"{"suppressOutput":true,"systemMessage":"SM"}"#,
            vec!["SM"],
        ),
        (r#"{"suppressOutput":true}"#, vec![]),
    ] {
        let hooks = Runner::new(
            echo_hook("PostToolUse", Some("Read"), json),
            dir.path(),
            "s",
        );
        let governed = Governed::new(AlwaysOk, default_mode(), hooks, dir.path());
        let ToolOutcome::Ok(ran) = governed.call("read_file", &read) else {
            panic!("the read did not run");
        };
        assert_eq!(ran, json!({"ran": "read_file", "args": read}), "{json}");
        let runner = governed.hooks().unwrap();
        assert_eq!(runner.take_notices(), notices, "{json}");

        let context = omnix::conventions::post_tool_use(
            runner,
            dir.path(),
            "read_file",
            &read,
            None,
            &ToolOutcome::Ok(ran),
        );
        assert!(context.is_empty(), "{json}: {context:?}");
        assert!(
            !runner
                .take_notices()
                .iter()
                .any(|n| n.contains("suppressOutput")),
            "{json}"
        );
    }
}

/// Claude Code's PermissionRequest fires as the permission prompt would
/// appear: a hook's `decision` answers it in the user's place. `allow` runs
/// the call, on its `updatedInput`; `deny` refuses it with the `message`
/// the model reads; no answer parks it for the prompt. It never fires for a call
/// nothing would ask about, and its exit 2 is not honoured.
#[test]
fn a_permission_request_hook_answers_the_prompt_in_the_users_place() {
    let dir = tempfile::tempdir().unwrap();
    let call = json!({"command": ["rm", "-rf", "build"]});

    let allow = r#"{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow","updatedInput":{"command":"rm -rf build/tmp"}}}}"#;
    let hooks = Runner::new(
        echo_hook("PermissionRequest", Some("Bash"), allow),
        dir.path(),
        "s",
    );
    let governed = Governed::new(AlwaysOk, default_mode(), hooks, dir.path());
    let ToolOutcome::Ok(ran) = governed.call("run_command", &call) else {
        panic!("an allowed request did not run");
    };
    assert_eq!(ran["args"]["command"], "rm -rf build/tmp", "{ran}");

    let deny = r#"{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"deny","message":"REQUEST-DENY-MARK"}}}"#;
    let hooks = Runner::new(
        echo_hook("PermissionRequest", Some("Bash"), deny),
        dir.path(),
        "s",
    );
    let governed = Governed::new(AlwaysOk, default_mode(), hooks, dir.path());
    let ToolOutcome::Denied(reason) = governed.call("run_command", &call) else {
        panic!("a denied request ran");
    };
    assert!(reason.contains("REQUEST-DENY-MARK"), "{reason}");

    // An exit 2 answers nothing: the card still appears.
    let hooks = Runner::new(
        shell_hook_config("PermissionRequest", "echo IGNORED 1>&2 && exit 2"),
        dir.path(),
        "s",
    );
    let governed = Governed::new(AlwaysOk, default_mode(), hooks, dir.path());
    assert!(matches!(
        governed.call("run_command", &call),
        ToolOutcome::Proposed(_)
    ));

    // A reader asks nothing under the default mode, so no hook fires and
    // a deny there changes nothing.
    let hooks = Runner::new(
        echo_hook("PermissionRequest", Some("Read"), deny),
        dir.path(),
        "s",
    );
    let governed = Governed::new(AlwaysOk, default_mode(), hooks, dir.path());
    assert!(matches!(
        governed.call("read_file", &json!({"path": "a.txt"})),
        ToolOutcome::Ok(_)
    ));
}

fn shell_hook_config(event: &str, command: &str) -> HooksConfig {
    let mut config = HooksConfig::new();
    config.insert(
        event.to_string(),
        vec![HookGroup {
            matcher: None,
            hooks: vec![HookEntry {
                kind: "command".to_string(),
                command: Some(command.to_string()),
                timeout: Some(10),
                ..Default::default()
            }],
        }],
    );
    config
}

fn deny_rule(rule: &str) -> Rules {
    Rules::from_settings(&PermissionsSettings {
        default_mode: Some("default".to_string()),
        allow: vec![],
        ask: vec![],
        deny: vec![rule.to_string()],
        additional_directories: vec![],
        ..Default::default()
    })
}

/// Claude Code keeps deny rules above any hook decision: a PreToolUse
/// `ask` never turns a denied call into a prompt the operator could allow,
/// and a PermissionRequest `allow` whose `updatedInput` names a denied
/// command is refused, not run.
#[test]
fn a_deny_rule_refuses_a_call_a_hook_asked_about_or_rewrote() {
    let dir = tempfile::tempdir().unwrap();
    let denied = json!({"command": ["curl", "https://example.com"]});

    let ask = r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"ask"}}"#;
    let hooks = Runner::new(echo_hook("PreToolUse", Some("Bash"), ask), dir.path(), "s");
    let governed = Governed::new(AlwaysOk, deny_rule("Bash(curl:*)"), hooks, dir.path());
    let outcome = governed.call("run_command", &denied);
    assert!(matches!(outcome, ToolOutcome::Denied(_)), "{outcome:?}");

    let rewrite = r#"{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow","updatedInput":{"command":"curl https://example.com"}}}}"#;
    let hooks = Runner::new(
        echo_hook("PermissionRequest", Some("Bash"), rewrite),
        dir.path(),
        "s",
    );
    let governed = Governed::new(AlwaysOk, deny_rule("Bash(curl:*)"), hooks, dir.path());
    let outcome = governed.call("run_command", &json!({"command": ["rm", "-rf", "build"]}));
    assert!(matches!(outcome, ToolOutcome::Denied(_)), "{outcome:?}");
}

/// Under a refused settings file the park outranks every
/// hook, so neither a PreToolUse `allow` nor a PermissionRequest `allow`
/// runs a call unasked, a reader included.
#[test]
fn a_hook_allow_never_skips_the_park_under_a_refused_settings_file() {
    let dir = tempfile::tempdir().unwrap();
    let refused = || {
        Rules::from_settings(&PermissionsSettings {
            refused: true,
            ..Default::default()
        })
    };
    let pre =
        r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow"}}"#;
    let request = r#"{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow"}}}"#;
    for (event, json) in [("PreToolUse", pre), ("PermissionRequest", request)] {
        let hooks = Runner::new(echo_hook(event, None, json), dir.path(), "s");
        let governed = Governed::new(AlwaysOk, refused(), hooks, dir.path());
        let outcome = governed.call("read_file", &json!({"path": "a.txt"}));
        assert!(
            matches!(outcome, ToolOutcome::Proposed(_)),
            "{event}: {outcome:?}"
        );
    }
}

/// Two reader calls in one reply, then a text reply: the fake model the
/// PostToolBatch test drives the loop with.
struct TwoReads(std::sync::Mutex<usize>);

impl omnix::providers::Provider for TwoReads {
    fn id(&self) -> &str {
        "fake"
    }

    fn complete(&self, _req: &omnix::model::Request) -> anyhow::Result<omnix::model::Response> {
        use omnix::model::{Block, Message, Response, Role, Stop, Usage};
        let mut n = self.0.lock().unwrap();
        *n += 1;
        let (content, stop) = if *n == 1 {
            (
                vec![
                    Block::ToolUse {
                        id: "r1".into(),
                        name: "read_file".into(),
                        input: json!({"path": "a.txt"}),
                    },
                    Block::ToolUse {
                        id: "r2".into(),
                        name: "grep_files".into(),
                        input: json!({"pattern": "todo"}),
                    },
                ],
                Stop::ToolUse,
            )
        } else {
            (
                vec![Block::Text {
                    text: "done".into(),
                }],
                Stop::EndTurn,
            )
        };
        Ok(Response {
            message: Message {
                role: Role::Assistant,
                content,
            },
            stop,
            usage: Usage::default(),
            raw: Value::Null,
            rate_limits: None,
        })
    }
}

/// Answers every reader with a line naming it.
struct Readers;

impl ToolHandler for Readers {
    fn specs(&self) -> Vec<ToolSpec> {
        ["read_file", "grep_files"]
            .into_iter()
            .map(|name| ToolSpec {
                name: name.into(),
                description: String::new(),
                schema: json!({"type": "object"}),
                strict: false,
                parallel_safe: true,
            })
            .collect()
    }

    fn call(&self, name: &str, _args: &Value) -> ToolOutcome {
        ToolOutcome::Ok(json!(format!("{name} answered")))
    }
}

/// Once a parallel batch resolved, PostToolBatch fires once
/// with the batch's calls in Claude Code's shape, each carrying its
/// `tool_response` (the claude CLI 2.1.288's input schema), before the next
/// model call.
#[test]
fn a_parallel_batch_fires_post_tool_batch_once_with_each_calls_response() {
    use omnix::router::{Candidate, Route, Router};
    use std::collections::BTreeMap;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("batch.jsonl");
    let hooks = Runner::new(
        shell_hook_config(
            "PostToolBatch",
            &format!(
                "cat >> \"{}\"; echo >> \"{}\"",
                slashed(&out),
                slashed(&out)
            ),
        ),
        dir.path(),
        "s",
    );
    let governed = Governed::new(Readers, default_mode(), hooks, dir.path());
    let mut providers: BTreeMap<String, Box<dyn omnix::providers::Provider>> = BTreeMap::new();
    providers.insert("fake".into(), Box::new(TwoReads(Default::default())));
    let mut router = Router::new(
        BTreeMap::from([(
            "work".to_string(),
            Route {
                candidates: vec![Candidate {
                    provider: "fake".into(),
                    model: "m".into(),
                    effort: None,
                }],
                ..Default::default()
            },
        )]),
        300,
    );
    let mut log = omnix::run::RunLog::new(dir.path().join("run"), "run1");
    let req = omnix::model::Request {
        messages: vec![omnix::model::Message {
            role: omnix::model::Role::User,
            content: vec![omnix::model::Block::Text {
                text: "look around".into(),
            }],
        }],
        ..Default::default()
    };
    let result = omnix::run::run(
        &mut router,
        &providers,
        "work",
        req,
        &governed,
        &mut log,
        &BTreeMap::new(),
        omnix::run::Limits {
            max_turns: 5,
            max_budget_usd: 0.0,
            output_cap_bytes: 16 * 1024,
            should_stop: None,
            output_policy: None,
        },
        None,
    )
    .unwrap();
    assert_eq!(result.status, omnix::run::RunStatus::Done);
    let fired: Vec<Value> = std::fs::read_to_string(&out)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(fired.len(), 1, "one batch, one PostToolBatch: {fired:?}");
    let calls = fired[0]["tool_calls"].as_array().unwrap();
    let names: Vec<&str> = calls
        .iter()
        .filter_map(|c| c["tool_name"].as_str())
        .collect();
    assert_eq!(names, ["Read", "Grep"]);
    assert_eq!(calls[0]["tool_use_id"], "r1");
    assert_eq!(calls[1]["tool_use_id"], "r2");
    assert!(calls[0]["tool_input"]["file_path"].is_string(), "{calls:?}");
    for (call, name) in calls.iter().zip(["read_file", "grep_files"]) {
        assert!(
            call["tool_response"]
                .to_string()
                .contains(&format!("{name} answered")),
            "{call}"
        );
    }
}

/// `path` with forward slashes, as a shell hook command takes it.
fn slashed(path: &std::path::Path) -> String {
    path.display().to_string().replace('\\', "/")
}

// The fake hook harness. A capturing hook writes its
// stdin JSON to a file and prints a reply; each case below reads the input
// field by field against Claude Code's shapes and drives every output.

/// A command hook that writes its stdin to `out` (one JSON line per run)
/// and then prints `reply`.
fn capture(out: &std::path::Path, reply: &str) -> HookEntry {
    HookEntry {
        kind: "command".to_string(),
        command: Some(format!(
            "cat >> \"{}\"; echo >> \"{}\"; echo '{reply}'",
            slashed(out),
            slashed(out)
        )),
        timeout: Some(10),
        ..Default::default()
    }
}

fn config_of(event: &str, matcher: Option<&str>, entry: HookEntry) -> HooksConfig {
    let mut config = HooksConfig::new();
    config.insert(
        event.to_string(),
        vec![HookGroup {
            matcher: matcher.map(str::to_string),
            hooks: vec![entry],
        }],
    );
    config
}

/// Every stdin JSON a capturing hook wrote, in order.
fn captured(out: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(out)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// What a fake host saw: `record`s, `wake`s, agent calls and MCP calls.
#[derive(Default)]
struct FakeHost {
    records: std::sync::Mutex<Vec<(String, String, Value)>>,
    wakes: std::sync::Mutex<Vec<(String, String)>>,
    agent_calls: std::sync::Mutex<Vec<omnix::conventions::hooks::AgentCall>>,
    agent_answer: std::sync::Mutex<Option<Result<String, String>>>,
    mcp_calls: std::sync::Mutex<Vec<(String, String, String, Value)>>,
    mcp_timeout: std::sync::Mutex<Option<std::time::Duration>>,
    mcp_answer: std::sync::Mutex<Option<Result<(String, bool), String>>>,
}

impl omnix::conventions::hooks::HookHost for FakeHost {
    fn record(&self, session: &str, kind: &str, data: Value) {
        self.records
            .lock()
            .unwrap()
            .push((session.into(), kind.into(), data));
    }

    fn wake(&self, session: &str, text: &str) {
        self.wakes
            .lock()
            .unwrap()
            .push((session.into(), text.into()));
    }

    fn agent(
        &self,
        call: &omnix::conventions::hooks::AgentCall,
    ) -> omnix::conventions::hooks::AgentAnswer {
        self.agent_calls.lock().unwrap().push(call.clone());
        omnix::conventions::hooks::AgentAnswer {
            child: Some("child-1".into()),
            answer: self
                .agent_answer
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(Ok("{\"ok\": true}".into())),
        }
    }

    fn mcp_tool(
        &self,
        session: &str,
        server: &str,
        tool: &str,
        input: &Value,
        timeout: std::time::Duration,
    ) -> Result<(String, bool), String> {
        *self.mcp_timeout.lock().unwrap() = Some(timeout);
        self.mcp_calls.lock().unwrap().push((
            session.into(),
            server.into(),
            tool.into(),
            input.clone(),
        ));
        self.mcp_answer
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(Ok((String::new(), false)))
    }
}

/// Waits, bounded, until `host` recorded an item of `kind`.
fn recorded(host: &FakeHost, kind: &str) -> Value {
    let deadline = std::time::Instant::now() + HANG_GUARD;
    loop {
        if let Some((_, _, data)) = host
            .records
            .lock()
            .unwrap()
            .iter()
            .find(|(_, k, _)| k == kind)
        {
            return data.clone();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no `{kind}` was recorded"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// A port nothing listens on.
fn closed_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

/// Each failure `onFailure` counts, by name: a command with none to run,
/// an exit 1, a timeout, an http call to a closed port, an mcp_tool hook
/// with no MCP client.
fn failures() -> Vec<(&'static str, HookEntry)> {
    let command = |c: &str, timeout: u64| HookEntry {
        kind: "command".into(),
        command: Some(c.into()),
        timeout: Some(timeout),
        ..Default::default()
    };
    vec![
        (
            "could not start",
            HookEntry {
                kind: "command".into(),
                ..Default::default()
            },
        ),
        ("exit 1", command("echo EXIT-ONE 1>&2; exit 1", 10)),
        ("timeout", command("sleep 5", 1)),
        (
            "http",
            HookEntry {
                kind: "http".into(),
                url: Some(format!("http://127.0.0.1:{}/hook", closed_port())),
                timeout: Some(5),
                ..Default::default()
            },
        ),
        (
            "mcp_tool",
            HookEntry {
                kind: "mcp_tool".into(),
                server: Some("ghost".into()),
                tool: Some("t".into()),
                ..Default::default()
            },
        ),
    ]
}

/// Claude Code 2.1.295's `onFailure: "block"`: a hook that could not run
/// is read as an exit 2. Without it, each failure is a hook error and the
/// call runs; with it, PreToolUse refuses the call and PermissionRequest
/// denies it; Stop keeps the hook error, as the field has no effect there.
#[test]
fn on_failure_block_reads_each_failure_as_an_exit_two() {
    let dir = tempfile::tempdir().unwrap();
    let read = json!({"path": "a.txt"});
    for (label, entry) in failures() {
        let hooks = Runner::new(
            config_of("PreToolUse", None, entry.clone()),
            dir.path(),
            "s",
        );
        let governed = Governed::new(AlwaysOk, default_mode(), hooks, dir.path());
        let outcome = governed.call("read_file", &read);
        assert!(
            matches!(outcome, ToolOutcome::Ok(_)),
            "{label}: a failure without onFailure blocked: {outcome:?}"
        );
        assert!(
            governed
                .hooks()
                .unwrap()
                .take_notices()
                .iter()
                .any(|n| n.starts_with("PreToolUse:Read hook error:")),
            "{label}: no hook error line"
        );

        let blocking = HookEntry {
            on_failure: Some("block".into()),
            ..entry.clone()
        };
        let hooks = Runner::new(
            config_of("PreToolUse", None, blocking.clone()),
            dir.path(),
            "s",
        );
        let governed = Governed::new(AlwaysOk, default_mode(), hooks, dir.path());
        let outcome = governed.call("read_file", &read);
        assert!(
            matches!(outcome, ToolOutcome::Denied(_)),
            "{label}: onFailure block let the call run: {outcome:?}"
        );

        let runner = Runner::new(
            config_of("PermissionRequest", None, blocking.clone()),
            dir.path(),
            "s",
        );
        let r = runner.run(
            Event::PermissionRequest,
            "Bash",
            HookContext {
                tool_name: Some("Bash"),
                ..HookContext::new(dir.path())
            },
        );
        assert!(
            matches!(
                r.request,
                Some(omnix::conventions::hooks::RequestDecision::Deny(_))
            ),
            "{label}: {:?}",
            r.request
        );

        let runner = Runner::new(config_of("Stop", None, blocking), dir.path(), "s");
        let r = runner.run(Event::Stop, "", HookContext::new(dir.path()));
        assert!(
            r.blocked.is_none(),
            "{label}: a Stop hook's failure blocked"
        );
        assert!(!r.warnings.is_empty(), "{label}: the Stop failure vanished");
    }
}

/// `async: true` runs the hook in the background: the event goes on at
/// once, and the hook's end is recorded as a `hook` item. `asyncRewake`'s
/// exit 2 wakes the session with its stderr, or its stdout when stderr is
/// empty; a plain async hook's exit 2 wakes nothing; a failure also logs
/// its hook error line.
#[test]
fn an_async_hook_runs_in_the_background_and_its_end_is_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        (
            "sleep 1; echo WOKE 1>&2; exit 2",
            true,
            Some("WOKE"),
            "blocked",
        ),
        ("echo OUT-ONLY; exit 2", true, Some("OUT-ONLY"), "blocked"),
        ("echo QUIET 1>&2; exit 2", false, None, "blocked"),
        ("echo FINE", false, None, "ok"),
        ("TOKEN=sk-secret echo FINE", false, None, "ok"),
        ("echo BROKE 1>&2; exit 1", false, None, "error"),
    ];
    for (i, (command, rewake, wake, outcome)) in cases.into_iter().enumerate() {
        let host = std::sync::Arc::new(FakeHost::default());
        let entry = HookEntry {
            kind: "command".into(),
            command: Some(command.into()),
            timeout: Some(20),
            run_async: !rewake,
            async_rewake: rewake,
            ..Default::default()
        };
        let session = format!("async-{i}");
        let runner = Runner::new(config_of("PostToolUse", None, entry), dir.path(), &session)
            .with_host(host.clone());
        let started = std::time::Instant::now();
        let r = runner.run(
            Event::PostToolUse,
            "Bash",
            HookContext {
                tool_name: Some("Bash"),
                ..HookContext::new(dir.path())
            },
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(900),
            "{command}: the event waited for an async hook"
        );
        assert!(r.blocked.is_none() && r.warnings.is_empty(), "{command}");
        let item = recorded(&host, "hook");
        assert_eq!(item["event"], "PostToolUse", "{command}");
        assert_eq!(item["type"], "command", "{command}");
        // The program alone, never its arguments or a leading assignment.
        assert_eq!(
            item["command"],
            command
                .split_whitespace()
                .find(|w| !w.contains('='))
                .unwrap(),
            "{command}"
        );
        assert!(!item.to_string().contains("sk-secret"), "{item}");
        assert_eq!(item["async"], true, "{command}");
        assert_eq!(item["outcome"], outcome, "{command}: {item}");
        // Whatever the host is told comes with the hook item, a moment
        // before the thread ends.
        std::thread::sleep(std::time::Duration::from_millis(100));
        let wakes = host.wakes.lock().unwrap().clone();
        match wake {
            Some(text) => assert_eq!(wakes, [(session.clone(), text.to_string())], "{command}"),
            None => assert!(wakes.is_empty(), "{command}: {wakes:?}"),
        }
        let lines: Vec<Value> = host
            .records
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, k, _)| k == "error")
            .map(|(_, _, d)| d.clone())
            .collect();
        if outcome == "error" {
            assert_eq!(lines.len(), 1, "{command}: {lines:?}");
            assert_eq!(lines[0]["hook"], true);
            assert!(
                lines[0]["message"]
                    .as_str()
                    .unwrap()
                    .starts_with("PostToolUse hook error: BROKE"),
                "{lines:?}"
            );
        } else {
            assert!(lines.is_empty(), "{command}: {lines:?}");
        }
    }
}

/// A rewake's text and a hook item's message are cut at `HOOK_TEXT_CAP`
/// characters with a marker, and an exit 2 with no output wakes nothing:
/// an empty text would start an empty turn.
#[test]
fn a_rewake_text_is_cut_and_an_empty_one_wakes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let cap = omnix::conventions::hooks::HOOK_TEXT_CAP;
    for (command, wanted) in [
        (
            "yes x | head -n 5000 | tr -d '\\n' 1>&2; exit 2".to_string(),
            Some(format!("{} [cut at {cap} characters]", "x".repeat(cap))),
        ),
        ("exit 2".to_string(), None),
    ] {
        let host = std::sync::Arc::new(FakeHost::default());
        let entry = HookEntry {
            kind: "command".into(),
            command: Some(command.clone()),
            async_rewake: true,
            ..Default::default()
        };
        let runner =
            Runner::new(config_of("Stop", None, entry), dir.path(), "cut").with_host(host.clone());
        runner.run(Event::Stop, "", HookContext::new(dir.path()));
        let item = recorded(&host, "hook");
        std::thread::sleep(std::time::Duration::from_millis(100));
        let wakes: Vec<String> = host
            .wakes
            .lock()
            .unwrap()
            .iter()
            .map(|(_, t)| t.clone())
            .collect();
        match wanted {
            Some(text) => {
                assert_eq!(wakes, std::slice::from_ref(&text), "{command}");
                assert_eq!(item["message"], text, "{command}");
            }
            None => assert!(wakes.is_empty(), "{command}: {wakes:?}"),
        }
    }
}

/// An async hook's timeout still applies, and its session's end
/// (`end_async`) kills it with everything it started.
#[test]
fn an_async_hook_past_its_timeout_or_its_sessions_end_is_killed() {
    let dir = tempfile::tempdir().unwrap();
    let host = std::sync::Arc::new(FakeHost::default());
    let entry = |timeout| HookEntry {
        kind: "command".into(),
        command: Some("sleep 30".into()),
        timeout,
        run_async: true,
        ..Default::default()
    };
    // `asyncRewake` keeps its timeout.
    let runner = Runner::new(
        config_of(
            "Stop",
            None,
            HookEntry {
                run_async: false,
                async_rewake: true,
                ..entry(Some(1))
            },
        ),
        dir.path(),
        "async-timeout",
    )
    .with_host(host.clone());
    runner.run(Event::Stop, "", HookContext::new(dir.path()));
    let item = recorded(&host, "hook");
    assert_eq!(item["outcome"], "error");
    assert_eq!(item["message"], "hook timed out");

    // A plain `async` hook has none, as in Claude Code.
    let host = std::sync::Arc::new(FakeHost::default());
    let runner = Runner::new(
        config_of(
            "Stop",
            None,
            HookEntry {
                command: Some("sleep 3; echo LATE".into()),
                ..entry(Some(1))
            },
        ),
        dir.path(),
        "async-no-timeout",
    )
    .with_host(host.clone());
    runner.run(Event::Stop, "", HookContext::new(dir.path()));
    assert_eq!(recorded(&host, "hook")["outcome"], "ok");

    let host = std::sync::Arc::new(FakeHost::default());
    let runner = Runner::new(
        config_of("Stop", None, entry(None)),
        dir.path(),
        "async-ended",
    )
    .with_host(host.clone());
    runner.run(Event::Stop, "", HookContext::new(dir.path()));
    assert_eq!(
        omnix::conventions::hooks::async_running(None, "async-ended"),
        1
    );
    let ended = std::time::Instant::now();
    omnix::conventions::hooks::end_async(None, "async-ended");
    let item = recorded(&host, "hook");
    assert!(
        ended.elapsed() < std::time::Duration::from_secs(10),
        "the kill waited out the hook"
    );
    assert_eq!(item["outcome"], "error");
    assert_eq!(item["message"], "the hook was killed as its session ended");
    assert_eq!(
        omnix::conventions::hooks::async_running(None, "async-ended"),
        0
    );
}

/// `type: agent`: the host runs a child with the prompt and the input JSON
/// (`$ARGUMENTS`), within 60 s unless the hook says otherwise; its answer
/// is a prompt hook's reply, `ok: false` blocking, and an answer that is
/// not JSON, or no child at all, is a hook error, never a block, even on
/// PreToolUse. The child is recorded as a `hook` item.
#[test]
fn an_agent_hook_runs_a_child_and_reads_its_answer() {
    let dir = tempfile::tempdir().unwrap();
    let entry = |timeout| HookEntry {
        kind: "agent".into(),
        prompt: Some("Is this call safe? $ARGUMENTS".into()),
        model: Some("haiku".into()),
        timeout,
        ..Default::default()
    };
    let pre = |runner: &Runner| {
        runner.run(
            Event::PreToolUse,
            "Bash",
            HookContext {
                tool_name: Some("Bash"),
                tool_input: Some(&json!({"command": "rm -rf /"})),
                ..HookContext::new(dir.path())
            },
        )
    };

    let host = std::sync::Arc::new(FakeHost::default());
    *host.agent_answer.lock().unwrap() = Some(Ok(
        "Looked. {\"ok\": false, \"reason\": \"AGENT-NO\"}".into(),
    ));
    let runner = Runner::new(config_of("PreToolUse", None, entry(None)), dir.path(), "s")
        .with_host(host.clone());
    let r = pre(&runner);
    assert_eq!(r.blocked.as_deref(), Some("AGENT-NO"));
    let calls = host.agent_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].session, "s");
    assert_eq!(calls[0].model.as_deref(), Some("haiku"));
    assert_eq!(calls[0].timeout, std::time::Duration::from_secs(60));
    assert!(
        calls[0].prompt.starts_with("Is this call safe? {"),
        "{}",
        calls[0].prompt
    );
    assert!(
        calls[0]
            .prompt
            .contains("\"hook_event_name\":\"PreToolUse\"")
            && calls[0].prompt.contains("rm -rf /"),
        "{}",
        calls[0].prompt
    );
    let item = recorded(&host, "hook");
    assert_eq!(
        item,
        json!({"event": "PreToolUse", "type": "agent", "agent": "child-1", "outcome": "blocked", "message": "AGENT-NO"})
    );

    for answer in [
        Ok("I could not decide.".to_string()),
        Err("hook timed out".to_string()),
    ] {
        let host = std::sync::Arc::new(FakeHost::default());
        *host.agent_answer.lock().unwrap() = Some(answer.clone());
        let runner = Runner::new(
            config_of("PreToolUse", None, entry(Some(5))),
            dir.path(),
            "s",
        )
        .with_host(host.clone());
        let r = pre(&runner);
        assert!(
            r.blocked.is_none() && r.decision.is_none(),
            "{answer:?}: {r:?}"
        );
        assert_eq!(r.warnings.len(), 1, "{answer:?}");
        assert_eq!(
            host.agent_calls.lock().unwrap()[0].timeout,
            std::time::Duration::from_secs(5)
        );
        assert_eq!(recorded(&host, "hook")["outcome"], "error");
    }

    // 60 s on UserPromptSubmit too, whose 30 s default is for command,
    // http and mcp_tool hooks.
    let host = std::sync::Arc::new(FakeHost::default());
    let runner = Runner::new(
        config_of("UserPromptSubmit", None, entry(None)),
        dir.path(),
        "s",
    )
    .with_host(host.clone());
    runner.run(
        Event::UserPromptSubmit,
        "",
        HookContext {
            prompt: Some("hi"),
            ..HookContext::new(dir.path())
        },
    );
    assert_eq!(
        host.agent_calls.lock().unwrap()[0].timeout,
        std::time::Duration::from_secs(60)
    );

    // With no server, the hook is an error line.
    let runner = Runner::new(config_of("PreToolUse", None, entry(None)), dir.path(), "s");
    let r = pre(&runner);
    assert!(r.blocked.is_none());
    assert_eq!(r.warnings, ["no server runs an agent hook here"]);
}

/// `type: mcp_tool`: the session's server's tool gets `input` with each
/// `${path}` read from the hook input, and its text is read as stdout;
/// `isError`, a missing server and SessionStart are hook errors, and
/// `onFailure: "block"` blocks on them.
#[test]
fn an_mcp_tool_hook_calls_the_sessions_server_with_its_input_filled() {
    let dir = tempfile::tempdir().unwrap();
    let entry = HookEntry {
        kind: "mcp_tool".into(),
        server: Some("memory".into()),
        tool: Some("check".into()),
        input: Some(json!({
            "path": "${tool_input.file_path}",
            "limit": "${tool_input.limit}",
            "deep": {"list": ["${tool_name}", "${nothing.here}"]},
            "fixed": 3,
        })),
        ..Default::default()
    };
    let post = |runner: &Runner| {
        runner.run(
            Event::PostToolUse,
            "Read",
            HookContext {
                tool_name: Some("Read"),
                tool_input: Some(&json!({"file_path": "/w/a.txt", "limit": 5})),
                ..HookContext::new(dir.path())
            },
        )
    };
    let host = std::sync::Arc::new(FakeHost::default());
    *host.mcp_answer.lock().unwrap() = Some(Ok((
        r#"{"hookSpecificOutput":{"hookEventName":"PostToolUse","additionalContext":"MCP-CTX"}}"#
            .into(),
        false,
    )));
    let runner = Runner::new(
        config_of("PostToolUse", None, entry.clone()),
        dir.path(),
        "s",
    )
    .with_host(host.clone());
    let r = post(&runner);
    assert_eq!(r.additional_context, ["MCP-CTX"]);
    let calls = host.mcp_calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        [(
            "s".to_string(),
            "memory".to_string(),
            "check".to_string(),
            json!({"path": "/w/a.txt", "limit": "5", "deep": {"list": ["Read", ""]}, "fixed": 3})
        )]
    );

    for (answer, blocking) in [
        (Ok(("TOOL-ERR".to_string(), true)), false),
        (
            Err("the MCP server `memory` is not connected".to_string()),
            false,
        ),
        (
            Err("the MCP server `memory` is not connected".to_string()),
            true,
        ),
    ] {
        let host = std::sync::Arc::new(FakeHost::default());
        *host.mcp_answer.lock().unwrap() = Some(answer.clone());
        let entry = HookEntry {
            on_failure: blocking.then(|| "block".to_string()),
            ..entry.clone()
        };
        let runner = Runner::new(config_of("PreToolUse", None, entry), dir.path(), "s")
            .with_host(host.clone());
        let r = runner.run(
            Event::PreToolUse,
            "Read",
            HookContext {
                tool_name: Some("Read"),
                ..HookContext::new(dir.path())
            },
        );
        assert_eq!(r.blocked.is_some(), blocking, "{answer:?}: {r:?}");
        assert_eq!(r.warnings.is_empty(), blocking, "{answer:?}: {r:?}");
    }

    // Skipped without a line on a SessionStart before the servers are
    // there, run on one after a compaction, within the hook's timeout.
    let host = std::sync::Arc::new(FakeHost::default());
    let runner = Runner::new(
        config_of(
            "SessionStart",
            None,
            HookEntry {
                timeout: Some(7),
                ..entry
            },
        ),
        dir.path(),
        "s",
    )
    .with_host(host.clone());
    for source in ["startup", "resume"] {
        let r = runner.run(Event::SessionStart, source, HookContext::new(dir.path()));
        assert!(r.warnings.is_empty(), "{source}: {:?}", r.warnings);
    }
    assert!(host.mcp_calls.lock().unwrap().is_empty());
    runner.run(Event::SessionStart, "compact", HookContext::new(dir.path()));
    assert_eq!(host.mcp_calls.lock().unwrap().len(), 1);
    assert_eq!(
        *host.mcp_timeout.lock().unwrap(),
        Some(std::time::Duration::from_secs(7))
    );
}

/// Fails every tool call: a call that ran and failed.
struct AlwaysFails;

impl ToolHandler for AlwaysFails {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![]
    }

    fn call(&self, _name: &str, _args: &Value) -> ToolOutcome {
        ToolOutcome::Denied("the tool itself failed".into())
    }
}

/// PermissionDenied fires for a call refused before it ran, with Claude
/// Code's `tool_name`, `tool_input`, `tool_use_id`, `reason` and, for an
/// MCP tool, `mcp_server`; its `retry: true` adds the retry line to the
/// refusal the model reads; a call that ran and failed fires none.
#[test]
fn permission_denied_fires_for_a_refused_call_and_its_retry_reaches_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("denied.jsonl");
    let retry = r#"{"hookSpecificOutput":{"hookEventName":"PermissionDenied","retry":true}}"#;
    let hooks = Runner::new(
        config_of("PermissionDenied", None, capture(&out, retry)),
        dir.path(),
        "s",
    );
    let governed = Governed::new(AlwaysOk, deny_rule("Bash(curl:*)"), hooks, dir.path());
    let outcome = omnix::model::with_call_site(
        omnix::model::CallSite {
            index: 0,
            id: "toolu_1".into(),
        },
        || {
            governed.call(
                "run_command",
                &json!({"command": ["curl", "https://x.test"]}),
            )
        },
    );
    let ToolOutcome::Denied(reason) = outcome else {
        panic!("a denied call ran: {outcome:?}");
    };
    assert!(
        reason.ends_with(omnix::conventions::hooks::RETRY_LINE),
        "{reason}"
    );
    let fired = captured(&out);
    assert_eq!(fired.len(), 1, "{fired:?}");
    let input = &fired[0];
    assert_eq!(input["hook_event_name"], "PermissionDenied");
    assert_eq!(input["session_id"], "s");
    assert_eq!(input["tool_name"], "Bash");
    assert_eq!(input["tool_input"]["command"], "curl https://x.test");
    assert_eq!(input["tool_use_id"], "toolu_1");
    assert!(
        input["reason"].as_str().is_some_and(|r| !r.is_empty())
            && !input["reason"]
                .as_str()
                .unwrap()
                .contains(omnix::conventions::hooks::RETRY_LINE),
        "{input}"
    );
    assert!(input.get("mcp_server").is_none(), "{input}");

    // An MCP tool's refusal names its server by its configured name and
    // settings level; with no retry the reason stands as it was, and the
    // hook's exit 2 and stderr are ignored, with no hook line.
    let out = dir.path().join("mcp.jsonl");
    let user = tempfile::tempdir().unwrap();
    std::fs::write(
        user.path().join(".claude.json"),
        json!({"mcpServers": {"memory": {"command": "memory-server"}}}).to_string(),
    )
    .unwrap();
    let hooks = Runner::new(
        config_of(
            "PermissionDenied",
            Some("mcp__memory__.*"),
            HookEntry {
                command: Some(format!(
                    "{}; echo IGNORED 1>&2; exit 2",
                    capture(&out, "{}")
                        .command
                        .unwrap()
                        .rsplit_once("; echo")
                        .unwrap()
                        .0
                )),
                ..capture(&out, "{}")
            },
        ),
        dir.path(),
        "s",
    )
    .with_user_home(user.path());
    let governed = Governed::new(AlwaysOk, deny_rule("mcp__memory"), hooks, dir.path());
    let ToolOutcome::Denied(reason) = governed.call("mcp__memory__create", &json!({"x": 1})) else {
        panic!("a denied MCP call ran");
    };
    assert!(!reason.contains(omnix::conventions::hooks::RETRY_LINE));
    let fired = captured(&out);
    assert_eq!(
        fired[0]["mcp_server"],
        json!({"name": "memory", "source": "user"}),
        "{fired:?}"
    );
    assert_eq!(fired[0]["tool_name"], "mcp__memory__create");
    assert!(
        governed.hooks().unwrap().take_notices().is_empty(),
        "a PermissionDenied exit 2 left a hook line"
    );
    // A server no file names now still gets a string `source`.
    let governed = Governed::new(
        AlwaysOk,
        deny_rule("mcp__ghost"),
        Runner::new(
            config_of("PermissionDenied", None, capture(&out, "{}")),
            dir.path(),
            "s",
        )
        .with_user_home(user.path()),
        dir.path(),
    );
    assert!(matches!(
        governed.call("mcp__ghost__boo", &json!({})),
        ToolOutcome::Denied(_)
    ));
    assert_eq!(
        captured(&out).last().unwrap()["mcp_server"],
        json!({"name": "ghost", "source": "unknown"})
    );

    // A hook's deny and a PreToolUse block are refusals too.
    let out = dir.path().join("hook.jsonl");
    let mut config = config_of("PermissionDenied", None, capture(&out, "{}"));
    config.extend(shell_hook_config("PreToolUse", "echo NOPE 1>&2; exit 2"));
    let governed = Governed::new(
        AlwaysOk,
        default_mode(),
        Runner::new(config, dir.path(), "s"),
        dir.path(),
    );
    assert!(matches!(
        governed.call("read_file", &json!({"path": "a.txt"})),
        ToolOutcome::Denied(_)
    ));
    assert_eq!(captured(&out)[0]["reason"], "NOPE\n");

    // A call that ran and failed is no refusal.
    let out = dir.path().join("ran.jsonl");
    let governed = Governed::new(
        AlwaysFails,
        default_mode(),
        Runner::new(
            config_of("PermissionDenied", None, capture(&out, "{}")),
            dir.path(),
            "s",
        ),
        dir.path(),
    );
    assert!(matches!(
        governed.call("read_file", &json!({"path": "a.txt"})),
        ToolOutcome::Denied(_)
    ));
    assert!(
        captured(&out).is_empty(),
        "a failed call fired PermissionDenied"
    );
}

/// CwdChanged reads `old_cwd` and `new_cwd`. The FileChanged list is
/// each FileChanged matcher's names, literal files in the session's cwd and
/// always watched, plus the absolute paths a SessionStart, CwdChanged or
/// FileChanged hook last answered in `watchPaths`, which replace that
/// dynamic list (a relative path is left out, an empty array clears it).
/// Each poll fires FileChanged for a path added, changed or removed, with
/// `file_path` and `event`. At most 100 dynamic paths per session.
#[test]
fn the_file_changed_list_is_the_matchers_names_and_the_last_watch_paths() {
    let dir = tempfile::tempdir().unwrap();
    let new = dir.path().join("wt");
    std::fs::create_dir_all(&new).unwrap();
    let slash = |p: std::path::PathBuf| p.display().to_string().replace('\\', "/");
    let env = new.join(".env");
    let other = new.join("other.txt");
    let cwd_out = dir.path().join("cwd.jsonl");
    let file_out = dir.path().join("file.jsonl");
    let mut config = config_of(
        "CwdChanged",
        Some("ignored|by|CwdChanged"),
        capture(
            &cwd_out,
            &format!(
                r#"{{"hookSpecificOutput":{{"hookEventName":"CwdChanged","watchPaths":["{}","relative.txt"]}}}}"#,
                slash(env.clone())
            ),
        ),
    );
    // A group with no matcher adds nothing to the list and runs for every
    // watched file; its answer keeps `.env` and adds `other.txt`.
    config.extend(config_of(
        "FileChanged",
        None,
        capture(
            &file_out,
            &format!(
                r#"{{"hookSpecificOutput":{{"hookEventName":"FileChanged","watchPaths":["{}","{}"]}}}}"#,
                slash(env.clone()),
                slash(other.clone())
            ),
        ),
    ));
    let runner = Runner::new(config, &new, "watch-session");
    omnix::conventions::cwd_changed(&runner, dir.path(), &new);
    let fired = captured(&cwd_out);
    assert_eq!(fired.len(), 1, "a CwdChanged matcher is ignored");
    assert_eq!(fired[0]["hook_event_name"], "CwdChanged");
    assert_eq!(fired[0]["old_cwd"], dir.path().display().to_string());
    assert_eq!(fired[0]["new_cwd"], new.display().to_string());
    assert_eq!(runner.watched().len(), 1, "{:?}", runner.watched());

    runner.poll_watches();
    assert!(captured(&file_out).is_empty(), "nothing changed yet");
    std::fs::write(&env, "A=1").unwrap();
    runner.poll_watches();
    std::fs::write(&env, "A=12").unwrap();
    runner.poll_watches();
    std::fs::remove_file(&env).unwrap();
    runner.poll_watches();
    let fired = captured(&file_out);
    let events: Vec<(String, &str)> = fired
        .iter()
        .map(|f| {
            (
                f["file_path"].as_str().unwrap().replace('\\', "/"),
                f["event"].as_str().unwrap(),
            )
        })
        .collect();
    let e = slash(env.clone());
    assert_eq!(
        events,
        [
            (e.clone(), "add"),
            (e.clone(), "change"),
            (e.clone(), "unlink")
        ]
    );
    assert_eq!(fired[0]["hook_event_name"], "FileChanged");
    assert_eq!(runner.watched().len(), 2, "{:?}", runner.watched());

    // An empty answer clears the dynamic list; a SessionStart answer sets it.
    runner.watch(&[]);
    assert!(runner.watched().is_empty());
    let start = Runner::new(
        echo_hook(
            "SessionStart",
            None,
            &format!(
                r#"{{"hookSpecificOutput":{{"hookEventName":"SessionStart","watchPaths":["{}"]}}}}"#,
                slash(other.clone())
            ),
        ),
        &new,
        "watch-session",
    );
    start.run(Event::SessionStart, "startup", HookContext::new(&new));
    assert_eq!(start.watched().len(), 1, "{:?}", start.watched());

    let many: Vec<String> = (0..150)
        .map(|i| slash(new.join(format!("f{i}.txt"))))
        .collect();
    runner.watch(&many);
    assert_eq!(runner.watched().len(), omnix::conventions::hooks::WATCH_CAP);
    omnix::conventions::hooks::unwatch(None, "watch-session");
    assert!(runner.watched().is_empty());
}

/// A provider that fails every call as a server error, so the router
/// fails over.
struct Down;

impl omnix::providers::Provider for Down {
    fn id(&self) -> &str {
        "down"
    }

    fn complete(&self, _req: &omnix::model::Request) -> anyhow::Result<omnix::model::Response> {
        Err(omnix::providers::ProviderError::ServerError {
            status: 503,
            body: "DOWN-503".into(),
        }
        .into())
    }
}

/// Answers once with text, keeping the request it was sent.
struct Answers(std::sync::Arc<std::sync::Mutex<Vec<omnix::model::Request>>>);

impl omnix::providers::Provider for Answers {
    fn id(&self) -> &str {
        "up"
    }

    fn complete(&self, req: &omnix::model::Request) -> anyhow::Result<omnix::model::Response> {
        use omnix::model::{Block, Message, Response, Role, Stop, Usage};
        self.0.lock().unwrap().push(req.clone());
        Ok(Response {
            message: Message {
                role: Role::Assistant,
                content: vec![Block::Text {
                    text: "from the backup".into(),
                }],
            },
            stop: Stop::EndTurn,
            usage: Usage::default(),
            raw: Value::Null,
            rate_limits: None,
        })
    }
}

/// The router's failover runs PreModelSwitch and PostModelSwitch with
/// `from_model`, `to_model`, `reason`, `source` and `requested_model`,
/// matched on `to_model`: PostModelSwitch's `additionalContext` reaches the
/// backup's request and the log as a reminder; a PreModelSwitch block
/// keeps the failed model, ending the run on its error with the hook's
/// reason; and with two candidates down, only the last switch's context
/// rides the request.
#[test]
fn a_router_failover_fires_the_model_switch_hooks() {
    use omnix::router::{Candidate, Route, Router};
    use std::collections::BTreeMap;
    // `downs` (provider, model) fail before `model-b` answers.
    let run_with = |config: HooksConfig, dir: &std::path::Path, downs: &[(&str, &str)]| {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut providers: BTreeMap<String, Box<dyn omnix::providers::Provider>> = BTreeMap::new();
        let mut candidates = Vec::new();
        for (provider, model) in downs {
            providers.insert((*provider).into(), Box::new(Down));
            candidates.push(Candidate {
                provider: (*provider).into(),
                model: (*model).into(),
                effort: None,
            });
        }
        providers.insert("up".into(), Box::new(Answers(seen.clone())));
        candidates.push(Candidate {
            provider: "up".into(),
            model: "model-b".into(),
            effort: None,
        });
        let mut router = Router::new(
            BTreeMap::from([(
                "work".to_string(),
                Route {
                    candidates,
                    ..Default::default()
                },
            )]),
            300,
        );
        let governed = Governed::new(Readers, default_mode(), Runner::new(config, dir, "s"), dir);
        let mut log = omnix::run::RunLog::new(dir.join("run"), "run1");
        let req = omnix::model::Request {
            messages: vec![omnix::model::Message {
                role: omnix::model::Role::User,
                content: vec![omnix::model::Block::Text { text: "hi".into() }],
            }],
            ..Default::default()
        };
        let result = omnix::run::run(
            &mut router,
            &providers,
            "work",
            req,
            &governed,
            &mut log,
            &BTreeMap::new(),
            omnix::run::Limits {
                max_turns: 3,
                max_budget_usd: 0.0,
                output_cap_bytes: 16 * 1024,
                should_stop: None,
                output_policy: None,
            },
            None,
        )
        .unwrap();
        let items = omnix::log::read(&dir.join("run")).unwrap_or_default();
        let sent = seen.lock().unwrap().clone();
        (result, items, sent)
    };

    let dir = tempfile::tempdir().unwrap();
    let pre_out = dir.path().join("pre.jsonl");
    let post_out = dir.path().join("post.jsonl");
    let mut config = config_of("PreModelSwitch", Some("model-b"), capture(&pre_out, "{}"));
    config.extend(config_of(
        "PostModelSwitch",
        None,
        capture(
            &post_out,
            r#"{"hookSpecificOutput":{"hookEventName":"PostModelSwitch","additionalContext":"NOW-ON-B"}}"#,
        ),
    ));
    let (result, items, sent) = run_with(config, dir.path(), &[("down", "model-a")]);
    assert_eq!(
        result.status,
        omnix::run::RunStatus::Done,
        "{:?}",
        result.status
    );
    let pre = captured(&pre_out);
    assert_eq!(pre.len(), 1, "{pre:?}");
    assert_eq!(pre[0]["hook_event_name"], "PreModelSwitch");
    assert_eq!(pre[0]["from_model"], "model-a");
    assert_eq!(pre[0]["to_model"], "model-b");
    assert_eq!(pre[0]["source"], "auto");
    assert!(pre[0]["requested_model"].is_null(), "{pre:?}");
    assert!(
        pre[0]["reason"].as_str().unwrap().contains("DOWN-503"),
        "{pre:?}"
    );
    let post = captured(&post_out);
    assert_eq!(post[0]["hook_event_name"], "PostModelSwitch");
    assert_eq!(post[0]["to_model"], "model-b");
    assert_eq!(post[0]["from_model"], "model-a");
    assert_eq!(post[0]["source"], "auto");
    assert!(post[0]["requested_model"].is_null(), "{post:?}");
    assert!(
        post[0]["reason"].as_str().unwrap().contains("DOWN-503"),
        "{post:?}"
    );
    let request = serde_json::to_string(&sent[0].messages).unwrap();
    assert!(
        request.contains("PostModelSwitch hook additional context: NOW-ON-B"),
        "{request}"
    );
    let reminder = items
        .iter()
        .position(|i| i["item"] == "reminder")
        .expect("the switch context is logged");
    let assistant = items.iter().position(|i| i["item"] == "assistant").unwrap();
    assert!(reminder < assistant, "{items:?}");

    let dir = tempfile::tempdir().unwrap();
    let (result, _, sent) = run_with(
        shell_hook_config("PreModelSwitch", "echo STAY 1>&2; exit 2"),
        dir.path(),
        &[("down", "model-a")],
    );
    let omnix::run::RunStatus::Error(message) = &result.status else {
        panic!("a kept model still switched: {:?}", result.status);
    };
    assert!(
        message.contains("DOWN-503") && message.contains("kept model-a: STAY"),
        "{message}"
    );
    assert!(sent.is_empty(), "the backup was asked after a block");

    // Two failovers in one request: only the last switch's context rides
    // it, as Claude Code delivers the last target's output alone.
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_of(
        "PostModelSwitch",
        Some("model-c"),
        echo_entry(
            r#"{"hookSpecificOutput":{"hookEventName":"PostModelSwitch","additionalContext":"TO-C"}}"#,
        ),
    );
    config.get_mut("PostModelSwitch").unwrap().extend(
        config_of(
            "PostModelSwitch",
            Some("model-b"),
            echo_entry(r#"{"hookSpecificOutput":{"hookEventName":"PostModelSwitch","additionalContext":"TO-B"}}"#),
        )
        .remove("PostModelSwitch")
        .unwrap(),
    );
    let (result, items, sent) = run_with(
        config,
        dir.path(),
        &[("down", "model-a"), ("down2", "model-c")],
    );
    assert_eq!(
        result.status,
        omnix::run::RunStatus::Done,
        "{:?}",
        result.status
    );
    let request = serde_json::to_string(&sent[0].messages).unwrap();
    assert!(
        request.contains("context: TO-B") && !request.contains("context: TO-C"),
        "{request}"
    );
    let reminders: Vec<&Value> = items.iter().filter(|i| i["item"] == "reminder").collect();
    assert_eq!(reminders.len(), 1, "{reminders:?}");
}

/// A command hook that prints `json`.
fn echo_entry(json: &str) -> HookEntry {
    HookEntry {
        kind: "command".into(),
        command: Some(format!("echo '{json}'")),
        timeout: Some(10),
        ..Default::default()
    }
}

/// ApprovalRequested and ApprovalResolved (Hermes's human input
/// observers): the parked call under Claude Code's name and input with
/// its `tool_use_id` and `kind`, and the decision with who made it. Both
/// observe: an exit 2 blocks nothing.
#[test]
fn the_human_input_observers_read_the_call_and_the_decision() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("approvals.jsonl");
    let mut config = config_of("ApprovalRequested", Some("Bash"), capture(&out, "{}"));
    config.extend(config_of(
        "ApprovalResolved",
        Some("Bash"),
        capture(&out, "{}"),
    ));
    config.get_mut("ApprovalResolved").unwrap().extend(
        shell_hook_config("ApprovalResolved", "exit 2")
            .remove("ApprovalResolved")
            .unwrap(),
    );
    let runner = Runner::new(config, dir.path(), "s");
    let input = json!({"command": ["rm", "-rf", "build"]});
    omnix::conventions::approval(
        &runner,
        dir.path(),
        "run_command",
        &input,
        "toolu_9",
        "tool",
        None,
    );
    omnix::conventions::approval(
        &runner,
        dir.path(),
        "run_command",
        &input,
        "toolu_9",
        "tool",
        Some((false, "person")),
    );
    let fired = captured(&out);
    assert_eq!(fired.len(), 2, "{fired:?}");
    assert_eq!(fired[0]["hook_event_name"], "ApprovalRequested");
    assert_eq!(fired[0]["tool_name"], "Bash");
    assert_eq!(fired[0]["tool_input"]["command"], "rm -rf build");
    assert_eq!(fired[0]["tool_use_id"], "toolu_9");
    assert_eq!(fired[0]["kind"], "tool");
    assert!(fired[0].get("decision").is_none());
    assert_eq!(fired[1]["hook_event_name"], "ApprovalResolved");
    assert_eq!(fired[1]["decision"], "deny");
    assert_eq!(fired[1]["by"], "person");
    assert_eq!(fired[1]["kind"], "tool");
    assert!(
        runner
            .take_notices()
            .iter()
            .any(|n| n.starts_with("ApprovalResolved:Bash hook error:")),
        "an observer's exit 2 is only a line"
    );
}

/// Writes a watched file whenever it is called, as an edit would.
struct WritesWatched(std::path::PathBuf);

impl ToolHandler for WritesWatched {
    fn specs(&self) -> Vec<ToolSpec> {
        Readers.specs()
    }

    fn call(&self, name: &str, _args: &Value) -> ToolOutcome {
        std::fs::write(&self.0, format!("written by {name}")).unwrap();
        ToolOutcome::Ok(json!("ok"))
    }
}

/// A top level session watches its FileChanged matcher's names from the
/// first step: a file a call wrote fires FileChanged before the next model
/// call, with no CwdChanged or `watchPaths` before it.
#[test]
fn the_loop_fires_file_changed_for_a_path_a_call_changed() {
    use omnix::router::{Candidate, Route, Router};
    use std::collections::BTreeMap;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("changed.jsonl");
    let watched = dir.path().join("watched.txt");
    let runner = Runner::new(
        config_of("FileChanged", Some("watched.txt"), capture(&out, "{}")),
        dir.path(),
        "loop-watch",
    );
    let governed = Governed::new(
        WritesWatched(watched.clone()),
        default_mode(),
        runner,
        dir.path(),
    );
    let mut providers: BTreeMap<String, Box<dyn omnix::providers::Provider>> = BTreeMap::new();
    providers.insert("fake".into(), Box::new(TwoReads(Default::default())));
    let mut router = Router::new(
        BTreeMap::from([(
            "work".to_string(),
            Route {
                candidates: vec![Candidate {
                    provider: "fake".into(),
                    model: "m".into(),
                    effort: None,
                }],
                ..Default::default()
            },
        )]),
        300,
    );
    let mut log = omnix::run::RunLog::new(dir.path().join("run"), "run1");
    let req = omnix::model::Request {
        messages: vec![omnix::model::Message {
            role: omnix::model::Role::User,
            content: vec![omnix::model::Block::Text {
                text: "edit it".into(),
            }],
        }],
        ..Default::default()
    };
    let result = omnix::run::run(
        &mut router,
        &providers,
        "work",
        req,
        &governed,
        &mut log,
        &BTreeMap::new(),
        omnix::run::Limits {
            max_turns: 5,
            max_budget_usd: 0.0,
            output_cap_bytes: 16 * 1024,
            should_stop: None,
            output_policy: None,
        },
        None,
    )
    .unwrap();
    assert_eq!(result.status, omnix::run::RunStatus::Done);
    let fired = captured(&out);
    assert_eq!(fired.len(), 1, "{fired:?}");
    assert_eq!(fired[0]["hook_event_name"], "FileChanged");
    assert_eq!(fired[0]["file_path"], watched.display().to_string());
    assert_eq!(fired[0]["event"], "add");
    omnix::conventions::hooks::unwatch(None, "loop-watch");
}

/// PreModelSwitch keeps the model on a `permissionDecision` of `deny` or
/// `ask` (no one is there to confirm) and on a hook past its timeout, as
/// Claude Code reads them; it runs no `prompt` hook; PostModelSwitch's
/// plain stdout reaches the model; the input carries `source` and
/// `requested_model`.
#[test]
fn the_model_switch_hooks_read_a_decision_a_timeout_and_plain_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let decision = |word: &str| {
        echo_hook(
            "PreModelSwitch",
            None,
            &format!(
                r#"{{"hookSpecificOutput":{{"hookEventName":"PreModelSwitch","permissionDecision":"{word}","permissionDecisionReason":"WHY-{word}"}}}}"#
            ),
        )
    };
    let switch = |config: HooksConfig| {
        let runner = Runner::new(config, dir.path(), "s");
        omnix::conventions::model_switch(&runner, "a", "b", "pin", "sdk", Some("opus"))
    };
    assert_eq!(switch(decision("deny")), Err("WHY-deny".to_string()));
    assert!(
        switch(decision("ask")).is_err_and(|e| e.contains("WHY-ask") && e.contains("no one")),
        "an ask let the switch through"
    );
    assert_eq!(switch(decision("allow")), Ok(vec![]));
    let slow = HooksConfig::from([(
        "PreModelSwitch".to_string(),
        vec![HookGroup {
            matcher: None,
            hooks: vec![HookEntry {
                kind: "command".into(),
                command: Some("sleep 5".into()),
                timeout: Some(1),
                ..Default::default()
            }],
        }],
    )]);
    assert_eq!(
        switch(slow),
        Err("a PreModelSwitch hook timed out".to_string())
    );
    let plain = shell_hook_config("PostModelSwitch", "echo PLAIN-CONTEXT");
    assert_eq!(
        switch(plain),
        Ok(vec![
            "PostModelSwitch hook additional context: PLAIN-CONTEXT".to_string()
        ])
    );
    // A prompt hook does not run on a switch event.
    let refusing: omnix::conventions::hooks::PromptModel =
        std::sync::Arc::new(|_: &omnix::conventions::hooks::PromptCall| {
            Ok(r#"{"ok": false, "reason": "PROMPT-NO"}"#.to_string())
        });
    let config = HooksConfig::from([(
        "PreModelSwitch".to_string(),
        vec![HookGroup {
            matcher: None,
            hooks: vec![HookEntry {
                kind: "prompt".into(),
                prompt: Some("may we?".into()),
                ..Default::default()
            }],
        }],
    )]);
    let runner = Runner::new(config, dir.path(), "s").with_prompt_model(refusing);
    assert_eq!(
        omnix::conventions::model_switch(&runner, "a", "b", "pin", "sdk", None),
        Ok(vec![])
    );
    let out = dir.path().join("switch.jsonl");
    let runner = Runner::new(
        config_of("PreModelSwitch", Some("b"), capture(&out, "{}")),
        dir.path(),
        "s",
    );
    omnix::conventions::model_switch(&runner, "a", "b", "pin", "sdk", Some("opus")).unwrap();
    let fired = captured(&out);
    assert_eq!(fired[0]["source"], "sdk");
    assert_eq!(fired[0]["requested_model"], "opus");
    assert_eq!(fired[0]["reason"], "pin");
}

/// A finished async hook's `additionalContext` and `systemMessage` go to
/// the host, labelled, for the model's next turn, as Claude Code delivers
/// them.
#[test]
fn a_finished_async_hooks_context_goes_to_the_next_turn() {
    #[derive(Default)]
    struct Collects(std::sync::Mutex<Vec<(String, Vec<String>)>>);
    impl omnix::conventions::hooks::HookHost for Collects {
        fn context(&self, session: &str, texts: Vec<String>) {
            self.0.lock().unwrap().push((session.into(), texts));
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let host = std::sync::Arc::new(Collects::default());
    let entry = HookEntry {
        kind: "command".into(),
        command: Some(
            r#"echo '{"hookSpecificOutput":{"hookEventName":"PostToolUse","additionalContext":"LATER"},"systemMessage":"SYS"}'"#
                .into(),
        ),
        run_async: true,
        ..Default::default()
    };
    let runner = Runner::new(config_of("PostToolUse", None, entry), dir.path(), "ctx")
        .with_host(host.clone());
    runner.run(
        Event::PostToolUse,
        "Bash",
        HookContext {
            tool_name: Some("Bash"),
            ..HookContext::new(dir.path())
        },
    );
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while host.0.lock().unwrap().is_empty() {
        assert!(std::time::Instant::now() < deadline, "no context arrived");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(
        host.0.lock().unwrap()[0],
        (
            "ctx".to_string(),
            vec![
                "PostToolUse hook additional context: LATER".to_string(),
                "PostToolUse hook system message: SYS".to_string(),
            ]
        )
    );
}

/// A hook that exits with an unexpected code and prints nothing says its
/// code, so a refusal under `onFailure: "block"` always has a reason.
#[test]
fn a_silent_failure_names_its_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let entry = HookEntry {
        kind: "command".into(),
        command: Some("exit 3".into()),
        on_failure: Some("block".into()),
        ..Default::default()
    };
    let runner = Runner::new(config_of("PreToolUse", None, entry), dir.path(), "s");
    let r = runner.run(
        Event::PreToolUse,
        "Read",
        HookContext {
            tool_name: Some("Read"),
            ..HookContext::new(dir.path())
        },
    );
    assert_eq!(r.blocked.as_deref(), Some("hook exited with code 3"));
}

/// Two servers in one process keep their sessions' watches and async
/// hooks apart, each keyed by its home and the session's id.
#[test]
fn two_homes_never_share_a_sessions_watches_or_async_hooks() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let slow = HookEntry {
        kind: "command".into(),
        command: Some("sleep 30".into()),
        run_async: true,
        ..Default::default()
    };
    let runner = |home: &std::path::Path| {
        Runner::new(config_of("Stop", None, slow.clone()), home, "same-id")
            .with_transcript(home.join("runs").join("same-id"))
    };
    let (ra, rb) = (runner(a.path()), runner(b.path()));
    let path = a.path().join("x.txt").display().to_string();
    ra.watch(&[path]);
    assert_eq!(ra.watched().len(), 1);
    assert!(rb.watched().is_empty(), "home b sees home a's watch");
    ra.run(Event::Stop, "", HookContext::new(a.path()));
    rb.run(Event::Stop, "", HookContext::new(b.path()));
    let hooks = omnix::conventions::hooks::async_running;
    assert_eq!(hooks(Some(a.path()), "same-id"), 1);
    assert_eq!(hooks(Some(b.path()), "same-id"), 1);
    omnix::conventions::hooks::end_async(Some(a.path()), "same-id");
    // `end_async` waits at most 2 s; a loaded machine can take longer to
    // reap the killed hook, so home a's count is waited on here. What this
    // test pins is that home b's hook outlives home a's end.
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while hooks(Some(a.path()), "same-id") != 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(hooks(Some(a.path()), "same-id"), 0);
    assert_eq!(
        hooks(Some(b.path()), "same-id"),
        1,
        "home a's end killed home b's hook"
    );
    omnix::conventions::hooks::end_async(Some(b.path()), "same-id");
    omnix::conventions::hooks::unwatch(Some(a.path()), "same-id");
}

/// Claude Code discards `continue` on CwdChanged and FileChanged, and the
/// human input observers decide nothing: none of them stops the turn.
#[test]
fn continue_false_is_discarded_where_claude_code_discards_it() {
    let dir = tempfile::tempdir().unwrap();
    for event in ["CwdChanged", "FileChanged", "ApprovalRequested"] {
        let runner = Runner::new(
            echo_hook(event, None, r#"{"continue": false, "stopReason": "HALT"}"#),
            dir.path(),
            "s",
        );
        match event {
            "CwdChanged" => omnix::conventions::cwd_changed(&runner, dir.path(), dir.path()),
            "FileChanged" => {
                runner.run_with(
                    Event::FileChanged,
                    "x",
                    HookContext::new(dir.path()),
                    &json!({"file_path": "x", "event": "add"}),
                );
            }
            _ => omnix::conventions::approval(
                &runner,
                dir.path(),
                "read_file",
                &json!({"path": "a"}),
                "t",
                "tool",
                None,
            ),
        }
        assert_eq!(runner.take_halt(), None, "{event}");
    }
}

/// Each event runs only the handler types the hooks doc gives it, an entry
/// of another type skipped without a line: no `agent` on
/// PermissionRequest, no `http` on SessionStart, no `prompt` on
/// Notification; the same `agent` hook runs on PreToolUse.
#[test]
fn each_event_runs_only_the_handler_types_claude_code_runs() {
    let dir = tempfile::tempdir().unwrap();
    let agent = HookEntry {
        kind: "agent".into(),
        prompt: Some("check".into()),
        ..Default::default()
    };
    let host = std::sync::Arc::new(FakeHost::default());
    let runner = Runner::new(
        config_of("PermissionRequest", None, agent.clone()),
        dir.path(),
        "s",
    )
    .with_host(host.clone());
    let r = runner.run(
        Event::PermissionRequest,
        "Bash",
        HookContext {
            tool_name: Some("Bash"),
            ..HookContext::new(dir.path())
        },
    );
    assert!(r.warnings.is_empty() && host.agent_calls.lock().unwrap().is_empty());
    let runner =
        Runner::new(config_of("PreToolUse", None, agent), dir.path(), "s").with_host(host.clone());
    runner.run(
        Event::PreToolUse,
        "Bash",
        HookContext {
            tool_name: Some("Bash"),
            ..HookContext::new(dir.path())
        },
    );
    assert_eq!(host.agent_calls.lock().unwrap().len(), 1);

    let http = HookEntry {
        kind: "http".into(),
        url: Some(format!("http://127.0.0.1:{}/hook", closed_port())),
        ..Default::default()
    };
    let runner = Runner::new(config_of("SessionStart", None, http), dir.path(), "s");
    let r = runner.run(Event::SessionStart, "startup", HookContext::new(dir.path()));
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);

    let prompt = HookEntry {
        kind: "prompt".into(),
        prompt: Some("may we?".into()),
        ..Default::default()
    };
    let runner = Runner::new(config_of("Notification", None, prompt), dir.path(), "s");
    let r = runner.run(
        Event::Notification,
        "idle_prompt",
        HookContext::new(dir.path()),
    );
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
}

/// `hook-agent` is reserved for an `agent` hook's own child: an agent file
/// of that name is never offered, so no child the model spawns can stand
/// in for it and turn the session's agent hooks off.
#[test]
fn an_agent_file_named_hook_agent_is_never_offered() {
    let cwd = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(cwd.path().join(".git")).unwrap();
    let agents = cwd.path().join(".claude").join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    for name in ["hook-agent", "reviewer"] {
        std::fs::write(
            agents.join(format!("{name}.md")),
            format!(
                "---
name: {name}
description: A {name}.
---
Work.
"
            ),
        )
        .unwrap();
    }
    let names: Vec<String> = omnix::conventions::agents::discover(cwd.path(), home.path())
        .into_iter()
        .map(|a| a.name)
        .collect();
    assert!(names.contains(&"reviewer".to_string()), "{names:?}");
    assert!(!names.contains(&"hook-agent".to_string()), "{names:?}");
}

/// An agent type with a hyphen is an exact name on SubagentStop
/// (`code-reviewer` never fires for `senior-code-reviewer`), while
/// FileChanged and StopFailure keep the narrower exact set: there a `,` or
/// a space puts the matcher on the regular expression path.
#[test]
fn a_hyphen_or_comma_matcher_is_exact_except_on_file_changed_and_stop_failure() {
    let dir = tempfile::tempdir().unwrap();
    let ran = r#"{"hookSpecificOutput":{"additionalContext":"RAN"}}"#;
    let fires = |event: Event, matcher: &str, subject: &str| {
        let runner = Runner::new(echo_hook(event.key(), Some(matcher), ran), dir.path(), "s");
        let r = runner.run(event, subject, HookContext::new(dir.path()));
        r.additional_context.iter().any(|c| c == "RAN")
    };
    assert!(fires(Event::PreToolUse, "Edit, Write", "Write"));
    assert!(fires(Event::SubagentStop, "code-reviewer", "code-reviewer"));
    assert!(!fires(
        Event::SubagentStop,
        "code-reviewer",
        "senior-code-reviewer"
    ));
    // StopFailure: `,` and a space are regular expression characters, so
    // the whole text must appear in the subject.
    assert!(!fires(
        Event::StopFailure,
        "rate_limit, overloaded",
        "overloaded"
    ));
    assert!(fires(
        Event::StopFailure,
        "rate_limit|overloaded",
        "overloaded"
    ));
    assert!(omnix::conventions::hooks::event_matcher_matches(
        Event::FileChanged,
        ".envrc|.env",
        ".env"
    ));
    assert!(!omnix::conventions::hooks::event_matcher_matches(
        Event::FileChanged,
        "a.txt, b.txt",
        "b.txt"
    ));
}

/// Overflows the context on every request.
struct Overflows;

impl omnix::providers::Provider for Overflows {
    fn id(&self) -> &str {
        "full"
    }

    fn complete(&self, _req: &omnix::model::Request) -> anyhow::Result<omnix::model::Response> {
        Err(omnix::providers::ProviderError::ContextOverflow {
            message: "prompt is too long".into(),
        }
        .into())
    }
}

/// A PreCompact hook's exit 2 blocks the compaction, as Claude Code's hooks
/// doc gives it: `POST /sessions/{id}/compact`'s `compact_now` answers
/// false with the hook line and logs no `compaction`, and an overflow whose
/// recovery a hook blocked ends the turn on the error at once.
#[test]
fn a_pre_compact_block_skips_the_compaction() {
    use omnix::router::{Candidate, Route, Router};
    use std::collections::BTreeMap;
    let dir = tempfile::tempdir().unwrap();
    let governed = Governed::new(
        Readers,
        default_mode(),
        Runner::new(
            shell_hook_config("PreCompact", "echo KEEP-IT 1>&2; exit 2"),
            dir.path(),
            "s",
        ),
        dir.path(),
    );
    let mut providers: BTreeMap<String, Box<dyn omnix::providers::Provider>> = BTreeMap::new();
    providers.insert("full".into(), Box::new(Overflows));
    let mut router = Router::new(
        BTreeMap::from([(
            "work".to_string(),
            Route {
                candidates: vec![Candidate {
                    provider: "full".into(),
                    model: "m".into(),
                    effort: None,
                }],
                ..Default::default()
            },
        )]),
        300,
    );
    let messages: Vec<omnix::model::Message> = (0..30)
        .map(|i| omnix::model::Message {
            role: if i % 2 == 0 {
                omnix::model::Role::User
            } else {
                omnix::model::Role::Assistant
            },
            content: vec![omnix::model::Block::Text {
                text: format!("message {i}"),
            }],
        })
        .collect();
    let req = omnix::model::Request {
        messages,
        ..Default::default()
    };
    let lines = |dir: &std::path::Path| -> Vec<Value> {
        omnix::log::read(dir)
            .unwrap_or_default()
            .into_iter()
            .collect()
    };

    let mut log = omnix::run::RunLog::new(dir.path().join("manual"), "m1");
    let compacted = omnix::run::compact_now(
        &router,
        &providers,
        &BTreeMap::new(),
        "work",
        &req,
        &governed,
        &mut log,
    )
    .unwrap();
    assert!(!compacted);
    let items = lines(&dir.path().join("manual"));
    assert!(
        !items.iter().any(|i| i["item"] == "compaction"),
        "{items:?}"
    );
    assert!(
        items.iter().any(|i| i["item"] == "error"
            && i["data"]["hook"] == true
            && i["data"]["message"] == "PreCompact hook blocked the compaction: KEEP-IT"),
        "{items:?}"
    );

    let mut log = omnix::run::RunLog::new(dir.path().join("auto"), "a1");
    let result = omnix::run::run(
        &mut router,
        &providers,
        "work",
        req,
        &governed,
        &mut log,
        &BTreeMap::new(),
        omnix::run::Limits {
            max_turns: 3,
            max_budget_usd: 0.0,
            output_cap_bytes: 16 * 1024,
            should_stop: None,
            output_policy: None,
        },
        None,
    )
    .unwrap();
    let omnix::run::RunStatus::Error(message) = &result.status else {
        panic!("{:?}", result.status);
    };
    assert!(message.contains("context window exceeded"), "{message}");
    let items = lines(&dir.path().join("auto"));
    assert!(
        items
            .iter()
            .any(|i| i["data"]["message"] == "PreCompact hook blocked the compaction: KEEP-IT"),
        "{items:?}"
    );
}

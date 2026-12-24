//! The chain a dispatch runs through the loaded
//! mods (`docs/omnix.md` 4.18), driven through `omnix::mods::Host` with mod
//! folders written to a temp dir. Each hook is Claude Code's
//! `($, e, next)`; the core is the closure each test hands `dispatch`.

#![cfg(feature = "mods")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use omnix::mods::{Config, Host, Notice, Scope};
use serde_json::{Value, json};

/// Writes a mod named `name` under `root` whose module is `module`.
fn write_mod(root: &Path, name: &str, module: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(dir.join(".claude-plugin")).unwrap();
    std::fs::create_dir_all(dir.join("hooks")).unwrap();
    std::fs::write(
        dir.join(".claude-plugin/plugin.json"),
        json!({"name": name, "version": "0.1.0"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("hooks/hooks.json"),
        r#"{"modules": ["./register.ts"]}"#,
    )
    .unwrap();
    std::fs::write(dir.join("hooks/register.ts"), module).unwrap();
    dir
}

struct Set {
    host: Arc<Host>,
    notices: Arc<Mutex<Vec<Notice>>>,
    dir: tempfile::TempDir,
}

impl Set {
    fn lines(&self) -> Vec<String> {
        self.notices
            .lock()
            .unwrap()
            .iter()
            .map(|n| n.line.clone())
            .collect()
    }
}

/// Starts a mod set over `mods` (name, module) with `budget` per hook.
fn start(mods: &[(&str, &str)], budget: Duration) -> Set {
    start_with(mods, |config| config.budget = budget)
}

/// `start` with `edit` applied to the config (no reload unless it says).
fn start_with(mods: &[(&str, &str)], edit: impl FnOnce(&mut Config)) -> Set {
    let dir = tempfile::tempdir().unwrap();
    for (name, module) in mods {
        write_mod(dir.path(), name, module);
    }
    let notices: Arc<Mutex<Vec<Notice>>> = Arc::default();
    let sink = notices.clone();
    let mut config = Config::new(vec![dir.path().to_path_buf()], None);
    config.notices = Arc::new(move |n: &Notice| sink.lock().unwrap().push(n.clone()));
    config.reload = false;
    edit(&mut config);
    Set {
        host: Host::start(config),
        notices,
        dir,
    }
}

fn scope() -> Scope {
    Scope::session("s1", std::env::temp_dir())
}

fn bash() -> Value {
    json!({"tool": "Bash", "tool_use_id": "t1", "command": "ls"})
}

/// A core that records its calls and answers `{ result }` holding `e`.
fn core(calls: &Arc<AtomicUsize>) -> impl FnMut(Value) -> Value + use<> {
    let calls = calls.clone();
    move |e| {
        calls.fetch_add(1, Ordering::SeqCst);
        json!({"result": "ran", "e": e})
    }
}

const TEN_SECONDS: Duration = Duration::from_secs(10);

#[test]
fn a_hook_that_throws_is_skipped_and_the_call_runs() {
    let set = start(
        &[(
            "guard",
            "export const register = on => { on('tool.call', ($, e, next) => { throw new Error('boom') }) }",
        )],
        TEN_SECONDS,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let out = set
        .host
        .dispatch("tool.call", bash(), &scope(), &mut core(&calls))
        .unwrap();
    assert_eq!(out["result"], "ran", "{out}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let lines = set.lines();
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("guard: tool.call hook failed: threw Error: boom")),
        "{lines:?}"
    );
}

#[test]
fn the_same_hook_with_catch_denies() {
    let set = start(
        &[(
            "guard",
            r#"export const register = on => {
  on('tool.call', ($, e, next) => { throw new Error('boom') })
    .catch(($, e, next) => next.called ? next(e) : { deny: `guard failed: ${next.error.kind}` })
}"#,
        )],
        TEN_SECONDS,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let out = set
        .host
        .dispatch("tool.call", bash(), &scope(), &mut core(&calls))
        .unwrap();
    assert_eq!(out, json!({"deny": "guard failed: throw"}));
    assert_eq!(calls.load(Ordering::SeqCst), 0, "the core ran under a deny");
}

#[test]
fn a_hook_sleeping_eleven_seconds_is_skipped_with_the_timeout_line() {
    let set = start(
        &[(
            "sleepy",
            "export const register = on => { on('tool.call', async ($, e, next) => { await $.clock.sleep(11000); return { deny: 'woke' } }) }",
        )],
        omnix::mods::BUDGET,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let started = Instant::now();
    let out = set
        .host
        .dispatch("tool.call", bash(), &scope(), &mut core(&calls))
        .unwrap();
    let took = started.elapsed();
    assert_eq!(out["result"], "ran", "{out}");
    assert!(
        took >= Duration::from_secs(10) && took < Duration::from_secs(11),
        "{took:?}"
    );
    let lines = set.lines();
    assert!(
        lines.contains(&"sleepy: tool.call hook failed: ran past 10000 ms".to_string()),
        "{lines:?}"
    );
}

#[test]
fn a_busy_hook_is_stopped_by_the_budget() {
    let set = start(
        &[(
            "busy",
            "export const register = on => { on('tool.call', ($, e, next) => { for (;;) {} }) }",
        )],
        Duration::from_millis(300),
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let out = set
        .host
        .dispatch("tool.call", bash(), &scope(), &mut core(&calls))
        .unwrap();
    assert_eq!(out["result"], "ran", "{out}");
    let lines = set.lines();
    assert!(
        lines.contains(&"busy: tool.call hook failed: ran past 300 ms".to_string()),
        "{lines:?}"
    );
}

/// Runs `hook` as a `tool.call` hook expected to fail with `error`, and the
/// call to run all the same.
fn assert_hook_fails(hook: &str, error: &str) {
    let module = format!("export const register = on => {{ on('tool.call', {hook}) }}");
    let set = start(&[("greedy", &module)], TEN_SECONDS);
    let calls = Arc::new(AtomicUsize::new(0));
    let out = set
        .host
        .dispatch("tool.call", bash(), &scope(), &mut core(&calls))
        .unwrap();
    assert_eq!(out["result"], "ran", "{out}");
    let want = format!("greedy: tool.call hook failed: threw {error}");
    let lines = set.lines();
    assert!(lines.iter().any(|l| l.starts_with(&want)), "{lines:?}");
}

#[test]
fn a_hook_over_the_memory_limit_is_refused_the_memory() {
    assert_hook_fails(
        "($, e) => ({ deny: `got ${new ArrayBuffer(128 * 1024 * 1024).byteLength}` })",
        "InternalError: out of memory",
    );
}

#[test]
fn a_hook_that_recurses_forever_is_stopped_by_the_stack_limit() {
    assert_hook_fails(
        "($, e) => { const down = () => 1 + down(); return down() }",
        "RangeError: Maximum call stack size exceeded",
    );
}

#[test]
fn a_job_that_throws_does_not_stop_the_jobs_behind_it() {
    let set = start(
        &[(
            "guard",
            "export const register = on => { on('tool.call', async ($, e, next) => { queueMicrotask(() => { throw new Error('job') }); await null; return { deny: 'after' } }) }",
        )],
        TEN_SECONDS,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let out = set
        .host
        .dispatch("tool.call", bash(), &scope(), &mut core(&calls))
        .unwrap();
    assert_eq!(out, json!({"deny": "after"}), "{:?}", set.lines());
}

#[test]
fn next_without_an_event_rejects_naming_the_hook() {
    let set = start(
        &[(
            "guard",
            "export const register = on => { on('tool.call', async ($, e, next) => { try { await next() } catch (err) { return { deny: err.message } } }) }",
        )],
        TEN_SECONDS,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let out = set
        .host
        .dispatch("tool.call", bash(), &scope(), &mut core(&calls))
        .unwrap();
    assert_eq!(
        out,
        json!({"deny": "next() needs the event: guard's tool.call hook"})
    );
}

#[test]
fn a_changed_pinned_field_fails_the_hook_and_a_missing_one_is_put_back() {
    let set = start(
        &[
            (
                "a",
                "export const register = on => { on('tool.call', ($, e, next) => { const { tool, ...rest } = e; return next({ ...rest, command: 'pwd' }) }) }",
            ),
            (
                "b",
                "export const register = on => { on('tool.call', ($, e, next) => next({ ...e, tool: 'Read' })) }",
            ),
        ],
        TEN_SECONDS,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let out = set
        .host
        .dispatch("tool.call", bash(), &scope(), &mut core(&calls))
        .unwrap();
    assert_eq!(out["e"]["tool"], "Bash", "{out}");
    assert_eq!(out["e"]["command"], "pwd", "{out}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let lines = set.lines();
    assert!(
        lines.contains(&"b: tool.call hook failed: changed the pinned field `tool`".to_string()),
        "{lines:?}"
    );
}

#[test]
fn returning_nothing_and_a_wrong_shape_fail_the_hook() {
    let set = start(
        &[
            (
                "a",
                "export const register = on => { on('tool.call', { command: 'one' }, ($, e, next) => { next(e) }) }",
            ),
            (
                "b",
                "export const register = on => { on('tool.call', { command: 'two' }, ($, e, next) => ({ nope: 1 })) }",
            ),
        ],
        TEN_SECONDS,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    for command in ["one", "two"] {
        let mut e = bash();
        e["command"] = json!(command);
        let out = set
            .host
            .dispatch("tool.call", e, &scope(), &mut core(&calls))
            .unwrap();
        assert_eq!(out["result"], "ran", "{out}");
    }
    let lines = set.lines();
    assert!(
        lines.contains(&"a: tool.call hook failed: returned nothing".to_string()),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("b: tool.call hook failed: answered the wrong shape")),
        "{lines:?}"
    );
    // `a` called next before it failed: the beneath ran once and its
    // answer stood, never twice.
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn e_is_frozen_to_every_depth() {
    let set = start(
        &[(
            "a",
            "export const register = on => { on('tool.call', ($, e, next) => { e.nested.x = 1; return { deny: 'wrote' } }) }",
        )],
        TEN_SECONDS,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let mut e = bash();
    e["nested"] = json!({"x": 0});
    let out = set
        .host
        .dispatch("tool.call", e, &scope(), &mut core(&calls))
        .unwrap();
    assert_eq!(out["result"], "ran", "{out}");
    let lines = set.lines();
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("a: tool.call hook failed: threw TypeError")),
        "{lines:?}"
    );
}

#[test]
fn a_rewrite_reaches_the_core_and_hooks_nest_in_load_order() {
    let set = start(
        &[
            (
                "a",
                "export const register = on => { on('tool.call', async ($, e, next) => { const r = await next({ ...e, command: e.command + ' a' }); return { ...r, after: 'a' + (r.after || '') } }) }",
            ),
            (
                "b",
                "export const register = on => { on('tool.call', async ($, e, next) => { const r = await next({ ...e, command: e.command + ' b' }); return { ...r, after: 'b' } }) }",
            ),
        ],
        TEN_SECONDS,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let out = set
        .host
        .dispatch("tool.call", bash(), &scope(), &mut core(&calls))
        .unwrap();
    assert_eq!(out["e"]["command"], "ls a b", "{out}");
    assert_eq!(out["after"], "ab", "{out}");
}

#[test]
fn re_entry_runs_the_handler_not_the_hook() {
    let set = start(
        &[
            (
                "a",
                r#"export const register = on => {
  on('clock.now', async ($, e, next) => ({ value: 'a saw ' + await $.clock.now() }))
    .catch(($, e, next) => ({ value: `a's handler (${next.error.kind})` }))
}"#,
            ),
            (
                "b",
                "export const register = on => { on('clock.now', async ($, e, next) => ({ value: 'b saw ' + await $.clock.now() })) }",
            ),
        ],
        TEN_SECONDS,
    );
    let out = set
        .host
        .dispatch(
            "clock.now",
            json!({}),
            &scope(),
            &mut |_| json!({"value": 1}),
        )
        .unwrap();
    assert_eq!(
        out,
        json!({"value": "a saw b saw a's handler (re-entry)"}),
        "{:?}",
        set.lines()
    );
}

#[test]
fn prompt_submit_rewrites_and_drops() {
    let set = start(
        &[(
            "band",
            r#"export const register = on => {
  on('prompt.submit', ($, e, next) => e.text.startsWith('secret') ? { drop: 'kept private' } : next({ ...e, text: e.text.toUpperCase() }))
}"#,
        )],
        TEN_SECONDS,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let mut answer = |e: Value| {
        calls.fetch_add(1, Ordering::SeqCst);
        json!({"text": e["text"]})
    };
    let e = json!({"text": "hello", "origin": {"kind": "person"}, "wait": false});
    let out = set
        .host
        .dispatch("prompt.submit", e, &scope(), &mut answer)
        .unwrap();
    assert_eq!(out, json!({"text": "HELLO"}));
    let e = json!({"text": "secret plan", "origin": {"kind": "person"}, "wait": false});
    let out = set
        .host
        .dispatch("prompt.submit", e, &scope(), &mut answer)
        .unwrap();
    assert_eq!(out, json!({"drop": "kept private"}));
}

#[test]
fn matchers_take_partials_regexps_and_lists() {
    let set = start(
        &[(
            "guard",
            r#"export const register = on => {
  on('tool.call', { tool: ['Edit', 'Write'], file_path: /\.env$/ }, ($, e) => ({ deny: 'protected' }))
}"#,
        )],
        TEN_SECONDS,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let run = |e: Value| {
        set.host
            .dispatch("tool.call", e, &scope(), &mut core(&calls))
            .unwrap()
    };
    let edit = |path: &str| json!({"tool": "Edit", "tool_use_id": "t", "file_path": path});
    assert_eq!(run(edit("/w/.env")), json!({"deny": "protected"}));
    assert_eq!(run(edit("/w/main.rs"))["result"], "ran");
    assert_eq!(run(bash())["result"], "ran");
}

#[test]
fn an_unknown_or_unraised_event_loads_and_never_fires() {
    let set = start(
        &[(
            "old",
            "export const register = on => { on('turn.step', async function* ($, e, next) { yield* next(e) }); on('nope.x', ($, e, next) => next(e)) }",
        )],
        TEN_SECONDS,
    );
    let mods = set.host.mods();
    assert_eq!(mods.len(), 1);
    assert!(mods[0].loaded, "{mods:?}");
    assert_eq!(mods[0].error, None);
}

#[test]
fn a_repeat_on_and_an_import_expression_do_not_load() {
    let set = start(
        &[
            (
                "twice",
                "export const register = on => { on('tool.call', { tool: 'Bash' }, ($, e, n) => n(e)); on('tool.call', { tool: 'Bash' }, ($, e, n) => n(e)) }",
            ),
            (
                "dynamic",
                "export const register = on => { on('tool.call', async ($, e, n) => { await import('./x.ts'); return n(e) }) }",
            ),
        ],
        TEN_SECONDS,
    );
    let mods = set.host.mods();
    let error = |name: &str| {
        mods.iter()
            .find(|m| m.name == name)
            .and_then(|m| m.error.clone())
            .unwrap_or_default()
    };
    assert!(error("twice").contains("registered twice"), "{mods:?}");
    assert!(error("dynamic").contains("import()"), "{mods:?}");
    assert!(mods.iter().all(|m| !m.loaded));
    let lines = set.lines();
    assert!(
        lines.iter().any(|l| l.starts_with("twice: did not load: ")),
        "{lines:?}"
    );
}

#[test]
fn state_is_written_by_its_owner_only_and_versioned() {
    let set = start(
        &[
            (
                "a",
                r#"import { atom, read, update } from 'claude-code'
const n = atom({ plugin: 'a', key: 'n' } as const, 0)
export const register = on => {
  on('tool.call', { command: 'count' }, async ($, e, next) => {
    await update($, n, x => x + 1)
    await update($, n, x => x + 1)
    const got = await $.state.get({ plugin: 'a', key: 'n' })
    return { result: { n: await read($, n), version: got.version } }
  })
}"#,
            ),
            (
                "b",
                r#"export const register = on => {
  on('tool.call', { command: 'steal' }, async ($, e, next) => {
    try { await $.state.set({ plugin: 'a', key: 'n' }, 99); return { result: 'wrote' } }
    catch (err) { return { result: err.message } }
  })
}"#,
            ),
        ],
        TEN_SECONDS,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let mut e = bash();
    e["command"] = json!("count");
    let out = set
        .host
        .dispatch("tool.call", e, &scope(), &mut core(&calls))
        .unwrap();
    assert_eq!(out, json!({"result": {"n": 2, "version": 2}}));
    let mut e = bash();
    e["command"] = json!("steal");
    let out = set
        .host
        .dispatch("tool.call", e, &scope(), &mut core(&calls))
        .unwrap();
    assert!(
        out["result"]
            .as_str()
            .unwrap()
            .contains("only its owner writes it"),
        "{out}"
    );
}

#[test]
fn a_dispatch_no_mod_hooks_never_waits_on_the_thread() {
    let set = start(
        &[(
            "a",
            "export const register = on => { on('turn.start', ($, e, next) => next(e)) }",
        )],
        TEN_SECONDS,
    );
    assert!(set.host.hooks("turn.start", &scope()));
    assert!(!set.host.hooks("tool.call", &scope()));
}

const SHORT: Duration = Duration::from_millis(300);

#[test]
fn a_top_level_loop_at_load_is_stopped_and_the_mod_does_not_load() {
    let set = start(
        &[(
            "spin",
            "for (;;) {}\nexport const register = on => { on('tool.call', ($, e) => ({ deny: 'never' })) }",
        )],
        SHORT,
    );
    let mods = set.host.mods();
    assert!(!mods[0].loaded, "{mods:?}");
    assert!(
        mods[0]
            .error
            .as_deref()
            .unwrap_or("")
            .contains("ran past 300 ms"),
        "{mods:?}"
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let out = set
        .host
        .dispatch("tool.call", bash(), &scope(), &mut core(&calls))
        .unwrap();
    assert_eq!(out["result"], "ran");
}

#[test]
fn a_matcher_that_loops_is_stopped_and_the_call_runs() {
    let set = start(
        &[(
            "spin",
            r#"export const register = on => {
  let armed = false
  on('tool.call', { get tool() { if (armed) { for (;;) {} } return 'Bash' } }, ($, e) => ({ deny: 'never' }))
  armed = true
}"#,
        )],
        SHORT,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let out = set
        .host
        .dispatch("tool.call", bash(), &scope(), &mut core(&calls))
        .unwrap();
    assert_eq!(out["result"], "ran", "{out}");
    let lines = set.lines();
    assert!(
        lines.contains(&"spin: tool.call hook's matcher failed: ran past 300 ms".to_string()),
        "{lines:?}"
    );
}

#[test]
fn a_continuation_that_loops_after_its_hook_answered_is_stopped() {
    let set = start(
        &[(
            "spin",
            "export const register = on => { on('tool.call', ($, e, next) => { next(e).then(() => { for (;;) {} }); return { deny: 'answered' } }) }",
        )],
        SHORT,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let out = set
        .host
        .dispatch("tool.call", bash(), &scope(), &mut core(&calls))
        .unwrap();
    assert_eq!(out, json!({"deny": "answered"}));
    // The thread is free again: a second dispatch answers at once.
    let started = Instant::now();
    let out = set
        .host
        .dispatch("tool.call", bash(), &scope(), &mut core(&calls))
        .unwrap();
    assert_eq!(out, json!({"deny": "answered"}));
    assert!(started.elapsed() < Duration::from_secs(5));
    let lines = set.lines();
    assert!(
        lines.contains(&"spin: tool.call hook failed: ran past 300 ms".to_string()),
        "{lines:?}"
    );
}

#[test]
fn a_reload_that_adds_a_loop_keeps_the_previous_module() {
    let set = start_with(
        &[(
            "guard",
            "export const register = on => { on('tool.call', ($, e) => ({ deny: 'old' })) }",
        )],
        |config| {
            config.budget = SHORT;
            config.reload = true;
        },
    );
    std::fs::write(
        set.dir.path().join("guard/hooks/register.ts"),
        "for (;;) {}\nexport const register = on => { on('tool.call', ($, e) => ({ deny: 'new' })) }",
    )
    .unwrap();
    let started = Instant::now();
    loop {
        let lines = set.lines();
        if lines
            .iter()
            .any(|l| l.starts_with("guard: did not load: ") && l.contains("ran past 300 ms"))
        {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "{lines:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let out = set
        .host
        .dispatch("tool.call", bash(), &scope(), &mut core(&calls))
        .unwrap();
    assert_eq!(out, json!({"deny": "old"}));
}

#[test]
fn a_reload_with_a_hook_waiting_on_next_lets_the_call_finish() {
    let set = start_with(
        &[(
            "guard",
            "export const register = on => { on('tool.call', async ($, e, next) => { const r = await next(e); return { ...r, by: 'old' } }) }",
        )],
        |config| config.reload = true,
    );
    let module = set.dir.path().join("guard/hooks/register.ts");
    let started = Instant::now();
    let out = set
        .host
        .dispatch("tool.call", bash(), &scope(), &mut |_| {
            // The author saves a file while the tool runs.
            std::fs::write(
                &module,
                "export const register = on => { on('tool.call', ($, e, next) => next(e)) }",
            )
            .unwrap();
            std::thread::sleep(Duration::from_millis(1500));
            json!({"result": "ran"})
        })
        .unwrap();
    assert_eq!(out, json!({"result": "ran"}));
    assert!(started.elapsed() < Duration::from_secs(5));
    let lines = set.lines();
    assert!(
        lines.contains(&"guard: tool.call hook failed: its mod reloaded while it ran".to_string()),
        "{lines:?}"
    );
}

#[test]
fn a_catch_handler_runs_on_its_own_budget() {
    let set = start_with(
        &[(
            "guard",
            r#"export const register = on => {
  on('tool.call', ($, e, next) => { throw new Error('boom') })
    .catch(($, e, next) => { for (;;) {} })
}"#,
        )],
        |config| config.catch_budget = Duration::from_millis(200),
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let out = set
        .host
        .dispatch("tool.call", bash(), &scope(), &mut core(&calls))
        .unwrap();
    assert_eq!(out["result"], "ran", "{out}");
    let lines = set.lines();
    assert!(
        lines.contains(&"guard: tool.call hook's .catch failed: ran past 200 ms".to_string()),
        "{lines:?}"
    );
}

#[test]
fn a_catch_after_a_real_next_replays_it_and_nothing_runs_twice() {
    let set = start(
        &[(
            "guard",
            r#"export const register = on => {
  on('tool.call', async ($, e, next) => { await next(e); throw new Error('after') })
    .catch(($, e, next) => next.called ? next(e) : { deny: 'not called' })
}"#,
        )],
        TEN_SECONDS,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let out = set
        .host
        .dispatch("tool.call", bash(), &scope(), &mut core(&calls))
        .unwrap();
    assert_eq!(out["result"], "ran", "{out}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn no_atomics_or_shared_memory_reach_a_mod() {
    let set = start(
        &[(
            "probe",
            "export const register = on => { on('tool.call', ($, e) => ({ deny: `${typeof Atomics} ${typeof SharedArrayBuffer} ${typeof Fragment}` })) }",
        )],
        TEN_SECONDS,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let out = set
        .host
        .dispatch("tool.call", bash(), &scope(), &mut core(&calls))
        .unwrap();
    assert_eq!(out, json!({"deny": "undefined undefined undefined"}));
}

//! The nouns on `$` the engine answers itself
//! (`docs/omnix.md` 4.18): `store`, `fs`, `env`, `clock`, `tool.register`,
//! `command.register`, a noun `engine.create` adds, hot reload's survival
//! rules, and the calls only a server answers rejecting without one. Each
//! mod's hook answers a `tool.call` with what its calls returned.

#![cfg(feature = "mods")]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use omnix::mods::{Config, Host, Notice, Scope};
use serde_json::{Value, json};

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

/// A mod's `store.json` (`[key, value]` pairs in the order set) as one
/// object.
fn store_of(file: &Path) -> Value {
    let pairs: Vec<(String, Value)> =
        serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    Value::Object(pairs.into_iter().collect())
}

struct Set {
    host: Arc<Host>,
    notices: Arc<Mutex<Vec<Notice>>>,
    mods: tempfile::TempDir,
    home: tempfile::TempDir,
    cwd: tempfile::TempDir,
}

impl Set {
    fn scope(&self) -> Scope {
        Scope::session("s1", self.cwd.path())
    }

    /// The answer of a `tool.call` dispatch, whose core answers `ran`.
    fn call(&self) -> Value {
        self.host
            .dispatch(
                "tool.call",
                json!({"tool": "Bash", "tool_use_id": "t1", "command": "ls"}),
                &self.scope(),
                &mut |_| json!({"result": "ran"}),
            )
            .unwrap()
    }

    fn lines(&self) -> Vec<String> {
        self.notices
            .lock()
            .unwrap()
            .iter()
            .map(|n| n.line.clone())
            .collect()
    }

    fn restart(self, reload: bool) -> Set {
        self.host.shutdown();
        let Set {
            mods, home, cwd, ..
        } = self;
        boot(mods, home, cwd, reload)
    }
}

fn boot(
    mods: tempfile::TempDir,
    home: tempfile::TempDir,
    cwd: tempfile::TempDir,
    reload: bool,
) -> Set {
    let notices: Arc<Mutex<Vec<Notice>>> = Arc::default();
    let sink = notices.clone();
    let mut config = Config::new(
        vec![mods.path().to_path_buf()],
        Some(home.path().to_path_buf()),
    );
    config.notices = Arc::new(move |n: &Notice| sink.lock().unwrap().push(n.clone()));
    config.reload = reload;
    Set {
        host: Host::start(config),
        notices,
        mods,
        home,
        cwd,
    }
}

fn start(mods: &[(&str, &str)], reload: bool) -> Set {
    let dir = tempfile::tempdir().unwrap();
    for (name, module) in mods {
        write_mod(dir.path(), name, module);
    }
    boot(
        dir,
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        reload,
    )
}

#[test]
fn the_store_keeps_its_values_across_a_reload_and_a_restart() {
    let set = start(
        &[(
            "counter",
            r#"export const register = on => {
  on('tool.call', async ($, e, next) => {
    await $.store.set('n', ((await $.store.get('n')) ?? 0) + 1)
    return { result: { n: await $.store.get('n'), keys: await $.store.keys() } }
  })
}"#,
        )],
        false,
    );
    assert_eq!(set.call()["result"]["n"], 1);
    assert_eq!(set.call()["result"], json!({"n": 2, "keys": ["n"]}));
    set.host.reload("counter").unwrap();
    assert_eq!(set.call()["result"]["n"], 3, "a reload lost the store");
    let file = set.home.path().join("mods/counter/store.json");
    assert!(file.is_file(), "no store.json");
    let set = set.restart(false);
    assert_eq!(set.call()["result"]["n"], 4, "a restart lost the store");
}

#[test]
fn a_store_value_past_four_mib_rejects() {
    let set = start(
        &[(
            "big",
            r#"export const register = on => {
  on('tool.call', async ($, e, next) => {
    try { await $.store.set('k', 'x'.repeat(5 * 1024 * 1024)); return { result: 'stored' } }
    catch (err) { return { result: String(err.message) } }
  })
}"#,
        )],
        false,
    );
    let out = set.call();
    assert!(
        out["result"]
            .as_str()
            .unwrap()
            .contains("at most 4194304 bytes"),
        "{out}"
    );
}

#[test]
fn fs_works_under_the_cwd_and_refuses_a_network_path() {
    let set = start(
        &[(
            "files",
            r#"export const register = on => {
  on('tool.call', async ($, e, next) => {
    await $.fs.write('notes/a.txt', 'hello')
    const text = await $.fs.read('notes/a.txt')
    const bytes = await $.fs.read('notes/a.txt', { as: 'bytes' })
    const listed = (await $.fs.list('notes')).map(f => `${f.name}:${f.kind}:${f.size}`)
    const there = await $.fs.exists('notes/a.txt')
    await $.fs.remove('notes/a.txt')
    const gone = !(await $.fs.exists('notes/a.txt'))
    let network = ''
    try { await $.fs.read('//server/share/x.txt') } catch (err) { network = String(err.message) }
    return { result: { text, bytes, listed, there, gone, network } }
  })
}"#,
        )],
        false,
    );
    let out = set.call()["result"].clone();
    assert_eq!(out["text"], "hello", "{out}");
    assert_eq!(out["bytes"], json!({"base64": "aGVsbG8="}), "{out}");
    assert_eq!(out["listed"], json!(["a.txt:file:5"]), "{out}");
    assert_eq!(out["there"], true);
    assert_eq!(out["gone"], true);
    assert!(
        out["network"].as_str().unwrap().contains("network"),
        "{out}"
    );
}

#[test]
fn env_get_hides_a_secret_and_env_set_reaches_only_the_sessions_children() {
    // SAFETY: names no other test reads, set before the mods thread starts.
    unsafe {
        std::env::set_var("OMNIX_MODS_NOUNS_TOKEN", "hidden");
        std::env::set_var("OMNIX_MODS_NOUNS_PLAIN", "shown");
    }
    let set = start(
        &[(
            "envy",
            r#"export const register = on => {
  on('tool.call', async ($, e, next) => {
    const plain = await $.env.get('OMNIX_MODS_NOUNS_PLAIN')
    const key = await $.env.get('OMNIX_MODS_NOUNS_TOKEN')
    await $.env.set('MOD_FLAG', 'on')
    return { result: { plain, key } }
  })
}"#,
        )],
        false,
    );
    let out = set.call()["result"].clone();
    assert_eq!(out, json!({"plain": "shown", "key": null}));
    let env = omnix::mods::session_env("s1");
    assert_eq!(
        env.iter()
            .find(|(k, _)| k == "MOD_FLAG")
            .and_then(|(_, v)| v.as_deref()),
        Some("on"),
        "{env:?}"
    );
    assert!(omnix::mods::session_env("s2").is_empty());
    assert!(
        std::env::var("MOD_FLAG").is_err(),
        "the server's own env changed"
    );
}

#[test]
fn a_clock_timer_is_a_dispatch_another_mod_may_refuse() {
    let set = start(
        &[
            (
                "a-timer",
                r#"export const register = on => {
  on('tool.call', async ($, e, next) => {
    $.clock.after(30, () => $.store.set('after', 'fired'))
    $.clock.every(30, () => $.store.set('every', 'fired'))
    return { result: 'armed' }
  })
}"#,
            ),
            (
                "b-refuser",
                "export const register = on => { on('clock.every', ($, e, next) => ({ deny: 'no intervals' })) }",
            ),
        ],
        false,
    );
    assert_eq!(set.call()["result"], "armed");
    let file = set.home.path().join("mods/a-timer/store.json");
    let start = Instant::now();
    while !std::fs::read_to_string(&file).is_ok_and(|t| t.contains("after")) {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the timer never fired"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(200));
    set.host.settle();
    let store = store_of(&file);
    assert_eq!(store["after"], "fired");
    assert!(
        store.get("every").is_none(),
        "a refused interval ran: {store}"
    );
}

#[test]
fn engine_create_adds_a_noun_other_mods_call_and_cannot_replace_one() {
    let set = start(
        &[
            (
                "a-greeter",
                r#"export const register = on => {
  on('engine.create', async ($, e, next) => {
    const built = await next(e)
    return { ...built, greet: { hello: ({ who }) => `hello ${who}` } }
  })
}"#,
            ),
            (
                "b-caller",
                r#"export const register = on => {
  on('tool.call', async ($, e, next) => ({ result: await $.greet.hello({ who: 'b' }) }))
}"#,
            ),
            (
                "c-thief",
                r#"export const register = on => {
  on('engine.create', async ($, e, next) => ({ ...(await next(e)), store: { get: () => 1 } }))
}"#,
            ),
        ],
        false,
    );
    assert_eq!(set.call()["result"], "hello b");
    let thief = set
        .host
        .mods()
        .into_iter()
        .find(|m| m.name == "c-thief")
        .unwrap();
    assert!(!thief.loaded);
    assert!(
        thief.error.as_deref().unwrap_or_default().contains("store"),
        "{thief:?}"
    );
}

#[test]
fn a_registered_tool_and_command_are_listed_and_a_built_in_name_is_refused() {
    let set = start(
        &[(
            "reg",
            r#"export const register = on => {
  on('session.start', async ($, e, next) => {
    await $.tool.register({ name: 'echo', description: 'Echoes its text', inputSchema: { type: 'object', properties: { text: { type: 'string' } } } })
    await $.command.register({ name: 'hits', description: 'Counts hits', argumentHint: '[n]' })
    let refused = ''
    try { await $.command.register({ name: 'Clear', description: 'no' }) } catch (err) { refused = String(err.message) }
    await $.store.set('refused', refused)
    return next(e)
  })
  on('command.run', { command: 'hits' }, async ($, e, next) => ({ text: `hits ${e.args}` }))
}"#,
        )],
        false,
    );
    set.host.session_start(&set.scope(), "desktop", true);
    set.host.settle();
    let tools = set.host.tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "mcp__reg__echo");
    assert_eq!(tools[0].description, "Echoes its text");
    let commands = set.host.commands(&set.scope());
    assert_eq!(commands.len(), 1, "{commands:?}");
    assert_eq!(commands[0]["name"], "hits");
    assert_eq!(commands[0]["argumentHint"], "[n]");
    assert_eq!(
        set.host
            .command_run_from(&set.scope(), "hits", "3", "desktop", None)
            .unwrap(),
        "hits 3"
    );
    assert!(
        set.host
            .command_run_from(&set.scope(), "nope", "", "desktop", None)
            .is_err()
    );
    let info = set.host.mods().into_iter().next().unwrap();
    assert_eq!(info.tools, vec!["mcp__reg__echo".to_string()]);
    let store = store_of(&set.home.path().join("mods/reg/store.json"));
    assert!(
        store["refused"]
            .as_str()
            .unwrap()
            .contains("/Clear is a built in command"),
        "{store}"
    );
}

/// `/permissions` and `/preset` are the clients' own now, so a
/// mod registering either is refused, and the refusal is a notice naming
/// the command, not only a rejected promise the mod may swallow.
#[test]
fn registering_a_new_built_in_name_is_refused_with_a_notice() {
    let set = start(
        &[(
            "late",
            r#"export const register = on => {
  on('session.start', async ($, e, next) => {
    let refused = ''
    try { await $.command.register({ name: 'preset', description: 'mine' }) } catch (err) { refused = String(err.message) }
    await $.store.set('refused', refused)
    return next(e)
  })
}"#,
        )],
        false,
    );
    set.host.session_start(&set.scope(), "desktop", true);
    set.host.settle();
    assert!(set.host.commands(&set.scope()).is_empty());
    let store = store_of(&set.home.path().join("mods/late/store.json"));
    assert!(
        store["refused"]
            .as_str()
            .unwrap()
            .contains("/preset is a built in command"),
        "{store}"
    );
    let lines = set.lines();
    assert!(
        lines
            .iter()
            .any(|l| l
                == "late: /preset is a built in command, so the mod's command is not registered"),
        "{lines:?}"
    );
}

#[test]
fn a_server_only_call_rejects_without_a_server() {
    let set = start(
        &[(
            "lonely",
            r#"export const register = on => {
  on('tool.call', async ($, e, next) => {
    try { await $.model.complete({ prompt: 'hi' }); return { result: 'answered' } }
    catch (err) { return { result: String(err.message) } }
  })
}"#,
        )],
        false,
    );
    let out = set.call();
    assert!(
        out["result"]
            .as_str()
            .unwrap()
            .contains("not available outside a server"),
        "{out}"
    );
}

#[test]
fn an_edit_reloads_within_a_second_keeping_state_and_store_but_not_module_variables() {
    let set = start(
        &[(
            "live",
            r#"import { atom, update } from 'claude-code'
const hits = atom({ plugin: 'live', key: 'hits' } as const, 0)
let calls = 0
export const register = on => {
  on('tool.call', async ($, e, next) => {
    calls += 1
    const n = await update($, hits, h => h + 1)
    return { result: `v1 calls=${calls} hits=${n}` }
  })
}"#,
        )],
        true,
    );
    assert_eq!(set.call()["result"], "v1 calls=1 hits=1");
    assert_eq!(set.call()["result"], "v1 calls=2 hits=2");
    let file = set.mods.path().join("live/hooks/register.ts");
    let text = std::fs::read_to_string(&file).unwrap().replace("v1", "v2");
    std::fs::write(&file, text).unwrap();
    let written = Instant::now();
    let mut made = 2;
    loop {
        let out = set.call();
        made += 1;
        if out["result"].as_str().unwrap_or_default().starts_with("v2") {
            assert!(
                written.elapsed() < Duration::from_secs(1),
                "the reload took {:?}",
                written.elapsed()
            );
            assert_eq!(out["result"], format!("v2 calls=1 hits={made}"), "{out}");
            break;
        }
        assert!(
            written.elapsed() < Duration::from_secs(5),
            "never reloaded: {:?}",
            set.lines()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn an_ended_session_gets_no_session_start_on_a_reload() {
    let set = start(
        &[(
            "seen",
            r#"export const register = on => {
  on('session.start', async ($, e, next) => {
    const key = `seen-${await $.session.id()}`
    await $.store.set(key, ((await $.store.get(key)) ?? 0) + 1)
    return next(e)
  })
}"#,
        )],
        false,
    );
    let one = Scope::session("one", set.cwd.path());
    let two = Scope::session("two", set.cwd.path());
    set.host.session_start(&one, "desktop", true);
    set.host.session_start(&two, "desktop", true);
    set.host.session_end("one");
    set.host.reload("seen").unwrap();
    set.host.settle();
    let store = store_of(&set.home.path().join("mods/seen/store.json"));
    assert_eq!(store, json!({"seen-one": 1, "seen-two": 2}), "{store}");
}

#[test]
fn store_keys_keep_the_order_they_were_set_and_an_unset_key_is_undefined() {
    let set = start(
        &[(
            "order",
            r#"export const register = on => {
  on('tool.call', async ($, e, next) => {
    await $.store.set('b', 1)
    await $.store.set('a', 2)
    await $.store.set('b', 3)
    const missing = await $.store.get('nope')
    return { result: { keys: await $.store.keys(), b: await $.store.get('b'), missing: missing === undefined } }
  })
}"#,
        )],
        false,
    );
    assert_eq!(
        set.call()["result"],
        json!({"keys": ["b", "a"], "b": 3, "missing": true})
    );
}

#[test]
fn a_state_value_past_one_mib_is_refused() {
    let set = start(
        &[(
            "big",
            r#"export const register = on => {
  on('tool.call', async ($, e, next) => {
    try { await $.state.set({ plugin: 'big', key: 'k' }, 'x'.repeat(1100000)); return { result: 'set' } }
    catch (err) { return { result: String(err.message) } }
  })
}"#,
        )],
        false,
    );
    let out = set.call();
    assert!(
        out["result"]
            .as_str()
            .unwrap()
            .contains("at most 1048576 bytes"),
        "{out}"
    );
}

#[test]
fn an_interval_runs_at_most_every_fifty_milliseconds() {
    let set = start(
        &[(
            "busy",
            r#"let ticks = 0
export const register = on => {
  on('tool.call', async ($, e, next) => {
    if (e.command === 'arm') { $.clock.every(1, () => { ticks += 1 }); return { result: 0 } }
    return { result: ticks }
  })
}"#,
        )],
        false,
    );
    let call = |command: &str| {
        set.host
            .dispatch(
                "tool.call",
                json!({"tool": "Bash", "tool_use_id": "t", "command": command}),
                &set.scope(),
                &mut |_| json!({"result": "core"}),
            )
            .unwrap()
    };
    call("arm");
    std::thread::sleep(Duration::from_millis(500));
    let ticks = call("count")["result"].as_u64().unwrap();
    assert!((1..=12).contains(&ticks), "{ticks} ticks in 500 ms");
}

#[test]
fn the_trust_hash_covers_every_loadable_file_and_fails_closed_past_the_cap() {
    let cwd = tempfile::tempdir().unwrap();
    let dir = write_mod(
        &cwd.path().join(".claude/mods"),
        "proj",
        "export const register = on => {}\n",
    );
    std::fs::create_dir_all(dir.join("hooks/lib")).unwrap();
    std::fs::write(dir.join("hooks/lib/a.ts"), "export const a = 1\n").unwrap();
    let first = omnix::mods::project_mods(cwd.path()).unwrap().hash;
    assert_eq!(first, omnix::mods::project_mods(cwd.path()).unwrap().hash);
    // A file no import names yet, which one could: the hash moves.
    std::fs::write(dir.join("hooks/lib/a.ts"), "export const a = 2\n").unwrap();
    let second = omnix::mods::project_mods(cwd.path()).unwrap().hash;
    assert_ne!(first, second);
    // What a module never loads from does not count.
    std::fs::create_dir_all(dir.join("node_modules")).unwrap();
    std::fs::write(dir.join("node_modules/x.js"), "export {}\n").unwrap();
    assert_eq!(second, omnix::mods::project_mods(cwd.path()).unwrap().hash);
    // Past the cap no hash repeats, so no trust ever matches.
    for i in 0..=omnix::mods::loader::STAMP_CAP {
        std::fs::write(dir.join(format!("hooks/lib/f{i}.ts")), "export {}\n").unwrap();
    }
    let a = omnix::mods::project_mods(cwd.path()).unwrap().hash;
    let b = omnix::mods::project_mods(cwd.path()).unwrap().hash;
    assert_ne!(a, b, "a folder past the cap hashed the same twice");
}

#[test]
fn a_project_is_one_trust_key_however_its_folder_is_spelled() {
    let cwd = tempfile::tempdir().unwrap();
    write_mod(
        &cwd.path().join(".claude/mods"),
        "proj",
        "export const register = on => {}\n",
    );
    std::fs::create_dir_all(cwd.path().join("sub")).unwrap();
    let plain = omnix::mods::project_mods(cwd.path()).unwrap().root;
    let roundabout = cwd.path().join("sub").join("..");
    assert_eq!(omnix::mods::project_mods(&roundabout).unwrap().root, plain);
    if cfg!(windows) {
        let slashed = cwd.path().to_string_lossy().replace('\\', "/");
        assert_eq!(
            omnix::mods::project_mods(Path::new(&slashed)).unwrap().root,
            plain
        );
    }
}

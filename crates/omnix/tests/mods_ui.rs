//! A mod's drawings (`docs/omnix.md` 4.18):
//! `ui.render` per surface, the tree checked before a client sees it, the
//! `mod.*` frames, seating, presses, and a drawing redrawn when the state it
//! read is written.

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
        r#"{"modules": ["./register.tsx"]}"#,
    )
    .unwrap();
    std::fs::write(dir.join("hooks/register.tsx"), module).unwrap();
    dir
}

struct Set {
    host: Arc<Host>,
    frames: Arc<Mutex<Vec<Value>>>,
    notices: Arc<Mutex<Vec<String>>>,
    _mods: tempfile::TempDir,
    cwd: tempfile::TempDir,
}

fn start(mods: &[(&str, &str)]) -> Set {
    let dir = tempfile::tempdir().unwrap();
    for (name, module) in mods {
        write_mod(dir.path(), name, module);
    }
    let frames: Arc<Mutex<Vec<Value>>> = Arc::default();
    let notices: Arc<Mutex<Vec<String>>> = Arc::default();
    let (f, n) = (frames.clone(), notices.clone());
    let mut config = Config::new(vec![dir.path().to_path_buf()], None);
    config.reload = false;
    config.frames = Some(Arc::new(move |frame: Value| f.lock().unwrap().push(frame)));
    config.notices = Arc::new(move |notice: &Notice| n.lock().unwrap().push(notice.line.clone()));
    Set {
        host: Host::start(config),
        frames,
        notices,
        _mods: dir,
        cwd: tempfile::tempdir().unwrap(),
    }
}

impl Set {
    fn scope(&self) -> Scope {
        Scope::session("s1", self.cwd.path())
    }

    /// The frames of kind `event` once `done` holds for them.
    fn frames_when(&self, event: &str, done: impl Fn(&[Value]) -> bool) -> Vec<Value> {
        let start = Instant::now();
        loop {
            self.host.settle();
            let got: Vec<Value> = self
                .frames
                .lock()
                .unwrap()
                .iter()
                .filter(|f| f["event"] == event)
                .cloned()
                .collect();
            if done(&got) {
                return got;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "no such {event} frames: {got:?}\nnotices: {:?}",
                self.notices.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The last tree drawn for `component`/`request` on `surface`.
    fn last_tree(&self, surface: &str, component: &str, request: &str) -> Option<Value> {
        self.frames
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|f| {
                f["event"] == "mod.ui"
                    && f["data"]["surface"] == surface
                    && f["data"]["component"] == component
                    && f["data"]["requestId"] == request
            })
            .map(|f| f["data"]["tree"].clone())
    }

    fn command(&self, name: &str) -> String {
        self.host
            .command_run_from(&self.scope(), name, "", "desktop", None)
            .unwrap()
    }
}

/// Claude Code's example band, as a mod (`band.tsx`, written fresh).
const BAND: &str = r#"import { atom, read, update } from 'claude-code'
const last = atom({ plugin: 'band', key: 'last' } as const, null)
const hidden = atom({ plugin: 'band', key: 'hidden' } as const, false)
export const register = on => {
  on('turn.complete', async ($, e, next) => { await update($, last, () => ({ tools: 2 })); return next(e) })
  on('ui.render', { component: 'AbovePrompt' }, async ($, e, next) => {
    const turn = await read($, last)
    if (turn === null || (await read($, hidden))) return next(e)
    const { Box, Button, Text } = $.ui.resolve(e)
    return (
      <Box>
        <Text dimColor>Last turn: {turn.tools} tool calls </Text>
        <Button key="hide" label="Hide" onPress={() => update($, hidden, () => true)} />
      </Box>
    )
  })
}
"#;

#[test]
fn a_band_draws_on_a_state_write_hides_on_a_press_and_never_logs() {
    let set = start(&[("band", BAND)]);
    let (_client, snapshot) = set.host.ui_connect("terminal", Some(160));
    assert_eq!(snapshot[0]["event"], "mod.client", "{snapshot:?}");
    assert_eq!(snapshot[1]["event"], "mod.reset", "{snapshot:?}");
    assert_eq!(snapshot[2]["event"], "mod.list", "{snapshot:?}");
    set.host
        .session_start(&set.scope(), set.host.client_surface(), true);
    assert_eq!(set.host.client_surface(), "terminal");
    // Nothing to draw yet: the engine's own.
    set.host.turn_complete(
        &set.scope(),
        json!({"answer": "hi", "durationMs": 1, "isAborted": false, "turnId": "t1", "reason": "answer"}),
    );
    let frames = set.frames_when("mod.ui", |f| {
        f.iter()
            .any(|f| f["data"]["component"] == "AbovePrompt" && f["data"]["tree"].is_object())
    });
    let band = frames
        .iter()
        .rev()
        .find(|f| f["data"]["component"] == "AbovePrompt")
        .unwrap();
    assert_eq!(band["surface"], "terminal");
    assert_eq!(band["data"]["mod"], "band");
    assert_eq!(band["data"]["requestId"], "s1");
    let tree = &band["data"]["tree"];
    assert_eq!(tree["type"], "Box");
    assert_eq!(
        tree["children"][0]["children"],
        json!(["Last turn: ", "2", " tool calls "])
    );
    let press = tree["children"][1]["props"]["onPress"].clone();
    assert_eq!(press["mod"], "band");
    // The press runs the mod's function; its write draws the band again,
    // now the engine's own (closed).
    let out = set
        .host
        .ui_event(
            "band",
            "press",
            json!({"requestId": "s1", "element": press["handle"], "surface": "terminal"}),
        )
        .unwrap();
    let _ = out;
    set.frames_when("mod.ui", |f| {
        f.last()
            .is_some_and(|f| f["data"]["closed"] == true && f["data"]["component"] == "AbovePrompt")
    });
    // A handle the drawing no longer holds is refused.
    let err = set
        .host
        .ui_event(
            "band",
            "press",
            json!({"requestId": "s1", "element": press["handle"]}),
        )
        .unwrap_err();
    assert_eq!(err.0, 404, "{err:?}");
}

const PANE: &str = r#"import { atom, read, update } from 'claude-code'
const calls = atom({ plugin: 'pane', key: 'calls' } as const, [])
let draws = 0
export const register = on => {
  on('session.start', async ($, e, next) => {
    await $.command.register({ name: 'pane', description: 'Opens the pane' })
    await $.command.register({ name: 'bump', description: 'Adds a call' })
    await $.command.register({ name: 'draws', description: 'Counts draws' })
    await $.command.register({ name: 'redraw', description: 'Invalidates' })
    await $.store.set('unasked', await $.ui.open({ id: 'calls', title: 'Calls' }))
    return next(e)
  })
  on('command.run', { command: 'pane' }, async $ => ({ text: JSON.stringify(await $.ui.open({ id: 'calls', title: 'Calls' })) }))
  on('command.run', { command: 'bump' }, async $ => { await update($, calls, l => [...l, 'Read']); return { text: 'ok' } })
  on('command.run', { command: 'draws' }, async $ => ({ text: String(draws) }))
  on('command.run', { command: 'redraw' }, async $ => { await $.ui.invalidate('ui.render'); return { text: 'ok' } })
  on('ui.render', { component: 'Pane', requestId: 'calls' }, async ($, e) => {
    draws += 1
    const { Box, Text } = $.ui.resolve(e)
    const list = await read($, calls)
    return (
      <Box flexDirection="column">
        <Text bold>{list.length} calls</Text>
        {list.map(c => <Text dimColor>{c}</Text>)}
      </Box>
    )
  })
}
"#;

#[test]
fn a_pane_opened_unasked_waits_for_a_wide_terminal_and_a_command_places_it() {
    let set = start(&[("pane", PANE)]);
    let (_c, _) = set.host.ui_connect("terminal", Some(100));
    set.host.session_start(&set.scope(), "terminal", true);
    set.host.settle();
    // Unasked at 100 columns: not placed, nothing drawn.
    let frames = set.frames.lock().unwrap().clone();
    assert!(
        !frames.iter().any(|f| f["data"]["component"] == "Pane"),
        "{frames:?}"
    );
    // In answer to the person's command: placed at any width.
    let answer: Value = serde_json::from_str(&set.command("pane")).unwrap();
    assert_eq!(answer, json!({"isPlaced": true}));
    set.frames_when("mod.ui", |f| {
        f.iter()
            .any(|f| f["data"]["component"] == "Pane" && f["data"]["tree"].is_object())
    });
    let tree = set.last_tree("terminal", "Pane", "calls").unwrap();
    assert_eq!(tree["children"][0]["children"], json!(["0", " calls"]));
    // A write to what it read draws it again, at once.
    set.command("bump");
    set.frames_when("mod.ui", |_| {
        set.last_tree("terminal", "Pane", "calls")
            .is_some_and(|t| t["children"][0]["children"] == json!(["1", " calls"]))
    });
    // The same props draw from the cache: no new draw.
    let before = set.command("draws");
    let (_c2, snapshot) = set.host.ui_connect("terminal", Some(100));
    set.host.settle();
    assert!(
        snapshot
            .iter()
            .any(|f| f["event"] == "mod.ui" && f["data"]["component"] == "Pane"),
        "{snapshot:?}"
    );
    assert_eq!(set.command("draws"), before, "a cached site drew again");
}

#[test]
fn a_desktop_always_places_and_a_wide_terminal_places_unasked() {
    for (surface, columns) in [("desktop", None), ("terminal", Some(160))] {
        let set = start(&[("pane", PANE)]);
        let (_c, _) = set.host.ui_connect(surface, columns);
        set.host.session_start(&set.scope(), surface, true);
        set.frames_when("mod.ui", |f| {
            f.iter()
                .any(|f| f["data"]["component"] == "Pane" && f["data"]["tree"].is_object())
        });
    }
}

#[test]
fn a_tree_the_surface_cannot_draw_is_refused_with_its_line_and_never_sent() {
    let set = start(&[(
        "bad",
        r#"export const register = on => {
  on('session.start', async ($, e, next) => { await $.ui.open({ id: 'bad', title: 'Bad' }); return next(e) })
  on('ui.render', { component: 'Pane' }, async ($, e) => ({ type: 'Svg', props: { source: '<svg/>' }, children: [] }))
  on('ui.fault', async ($, e, next) => { await $.ui.status(`fault: ${e.reason}`); return next(e) })
}"#,
    )]);
    let (_c, _) = set.host.ui_connect("desktop", None);
    set.host.session_start(&set.scope(), "desktop", true);
    let start = Instant::now();
    while !set
        .notices
        .lock()
        .unwrap()
        .iter()
        .any(|l| l.starts_with("bad: ui.render (Pane) refused: "))
    {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            set.notices.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let line = set
        .notices
        .lock()
        .unwrap()
        .iter()
        .find(|l| l.starts_with("bad: ui.render (Pane) refused: "))
        .cloned()
        .unwrap();
    assert!(
        line.contains("Svg") && line.ends_with("; the pane was closed"),
        "{line}"
    );
    let frames = set.frames_when("mod.status", |f| !f.is_empty());
    assert!(
        frames[0]["data"]["text"]
            .as_str()
            .unwrap()
            .starts_with("fault: ")
    );
    assert!(
        !set.frames
            .lock()
            .unwrap()
            .iter()
            .any(|f| f["event"] == "mod.ui" && f["data"]["tree"].is_object()),
        "a refused tree reached a client"
    );
}

#[test]
fn status_toast_and_log_are_frames_and_a_render_hook_writes_no_state() {
    let set = start(&[(
        "talk",
        r#"import { atom, update } from 'claude-code'
const n = atom({ plugin: 'talk', key: 'n' } as const, 0)
export const register = on => {
  on('session.start', async ($, e, next) => {
    await $.ui.status('working on it')
    await $.ui.toast('hello', { timeoutMs: 2000 })
    await $.ui.log('a row for the transcript')
    return next(e)
  })
  on('ui.render', { component: 'PromptHint' }, async ($, e) => {
    let refused = ''
    try { await update($, n, x => x + 1) } catch (err) { refused = String(err.message) }
    const { Text } = $.ui.resolve(e)
    return <Text>{refused}</Text>
  })
}"#,
    )]);
    let (_c, _) = set.host.ui_connect("desktop", None);
    set.host.session_start(&set.scope(), "desktop", true);
    let status = set.frames_when("mod.status", |f| !f.is_empty());
    assert_eq!(
        status[0]["data"],
        json!({"mod": "talk", "session": "s1", "text": "working on it"})
    );
    let toast = set.frames_when("mod.toast", |f| !f.is_empty());
    assert_eq!(toast[0]["data"]["timeoutMs"], 2000);
    let log = set.frames_when("mod.log", |f| !f.is_empty());
    assert_eq!(log[0]["data"]["to"], "transcript");
    set.frames_when("mod.ui", |f| {
        f.iter().any(|f| f["data"]["component"] == "PromptHint")
    });
    let tree = set.last_tree("desktop", "PromptHint", "s1").unwrap();
    assert!(
        tree["children"][0].as_str().unwrap().contains("only draws"),
        "{tree}"
    );
    // A new client's snapshot carries the status.
    let (_c2, snapshot) = set.host.ui_connect("terminal", Some(120));
    assert!(
        snapshot.iter().any(|f| f["event"] == "mod.status"),
        "{snapshot:?}"
    );
}

#[test]
fn a_tool_site_draws_for_its_call_and_a_resolve_hook_narrows_the_table() {
    let set = start(&[(
        "rows",
        r#"export const register = on => {
  on('ui.resolve', { component: 'ToolUse' }, async ($, e, next) => ({ elements: ['Text'] }))
  on('ui.render', { component: 'ToolUse' }, async ($, e) => {
    const { Text } = $.ui.resolve(e)
    return <Text bold>{e.props.tool}: {e.props.input.command}</Text>
  })
  on('ui.render', { component: 'ToolResult' }, async ($, e) => {
    const { Box, Text } = $.ui.resolve(e)
    return <Box><Text>done</Text></Box>
  })
}"#,
    )]);
    let (_c, _) = set.host.ui_connect("desktop", None);
    set.host.render_site(
        "ToolUse",
        "tu1",
        &set.scope(),
        json!({"tool": "Bash", "input": {"command": "ls"}}),
    );
    set.frames_when("mod.ui", |f| {
        f.iter().any(|f| f["data"]["requestId"] == "tu1")
    });
    let tree = set.last_tree("desktop", "ToolUse", "tu1").unwrap();
    assert_eq!(tree["children"], json!(["Bash", ": ", "ls"]));
    // ToolResult's table is whole: its Box draws.
    set.host.render_site(
        "ToolResult",
        "tu1",
        &set.scope(),
        json!({"tool": "Bash", "result": "x", "isError": false}),
    );
    set.frames_when("mod.ui", |f| {
        f.iter()
            .any(|f| f["data"]["component"] == "ToolResult" && f["data"]["tree"].is_object())
    });
}

#[test]
fn invalidate_draws_every_site_again() {
    let set = start(&[("pane", PANE)]);
    let (_c, _) = set.host.ui_connect("desktop", None);
    set.host.session_start(&set.scope(), "desktop", true);
    set.frames_when("mod.ui", |f| {
        f.iter().any(|f| f["data"]["component"] == "Pane")
    });
    let before: u64 = set.command("draws").parse().unwrap();
    set.command("redraw");
    let start = Instant::now();
    loop {
        set.host.settle();
        let now: u64 = set.command("draws").parse().unwrap();
        if now > before {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "no draw after invalidate"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A pane with a button, a status line, and a command to open it.
const PRESS: &str = r#"export const register = on => {
  on('session.start', async ($, e, next) => {
    await $.command.register({ name: 'open', description: 'Opens it' })
    await $.ui.status('on')
    return next(e)
  })
  on('command.run', { command: 'open' }, async $ => ({ text: JSON.stringify(await $.ui.open({ id: 'main', title: 'Main', focus: true, closeOnEscape: true, holdToasts: true, rows: 8, columns: 50 })) }))
  on('ui.render', { component: 'Pane', requestId: 'main' }, async ($, e) => {
    const { Box, Button } = $.ui.resolve(e)
    return <Box><Button label="Go" onPress={() => $.ui.status('pressed')} /></Box>
  })
}"#;

impl Set {
    fn pane_frames(&self, name: &str) -> Vec<Value> {
        self.frames
            .lock()
            .unwrap()
            .iter()
            .filter(|f| {
                f["event"] == "mod.ui"
                    && f["data"]["component"] == "Pane"
                    && f["data"]["mod"] == name
            })
            .cloned()
            .collect()
    }

    fn handle_of(&self, name: &str) -> Value {
        self.pane_frames(name)
            .last()
            .map(|f| f["data"]["tree"]["children"][0]["props"]["onPress"]["handle"].clone())
            .unwrap()
    }

    fn wait(&self, what: &str, done: impl Fn(&Set) -> bool) {
        let start = Instant::now();
        while !done(self) {
            self.host.settle();
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "{what}: {:?}",
                self.frames.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn a_reloaded_or_disabled_mod_takes_its_drawings_status_and_handles_with_it() {
    let set = start(&[("press", PRESS)]);
    let (_c, _) = set.host.ui_connect("desktop", None);
    set.host.session_start(&set.scope(), "desktop", true);
    set.frames_when("mod.status", |f| !f.is_empty());
    set.command("open");
    set.wait("the pane", |s| {
        s.pane_frames("press")
            .iter()
            .any(|f| f["data"]["tree"].is_object())
    });
    let old = set.handle_of("press");
    set.host.reload("press").unwrap();
    // The old drawing closed, the status cleared, the old handle gone.
    set.wait("closed and cleared", |s| {
        s.pane_frames("press")
            .iter()
            .any(|f| f["data"]["closed"] == true)
            && s.frames
                .lock()
                .unwrap()
                .iter()
                .any(|f| f["event"] == "mod.status" && f["data"]["text"].is_null())
    });
    let err = set
        .host
        .ui_event(
            "press",
            "press",
            json!({"requestId": "main", "element": old}),
        )
        .unwrap_err();
    assert_eq!(err.0, 404, "{err:?}");
    // Its session.start ran again; opened again, a new drawing's handle works.
    set.command("open");
    set.wait("drawn again", |s| {
        s.pane_frames("press")
            .last()
            .is_some_and(|f| f["data"]["tree"].is_object())
    });
    let new = set.handle_of("press");
    set.host
        .ui_event(
            "press",
            "press",
            json!({"requestId": "main", "element": new}),
        )
        .unwrap();
    // Turned off: the pane closes and its status goes.
    let before = set.pane_frames("press").len();
    set.host.set_enabled("press", false).unwrap();
    set.wait("closed on disable", |s| {
        s.pane_frames("press")
            .iter()
            .skip(before)
            .any(|f| f["data"]["closed"] == true)
    });
    let err = set
        .host
        .ui_event(
            "press",
            "press",
            json!({"requestId": "main", "element": new}),
        )
        .unwrap_err();
    assert_eq!(err.0, 404, "{err:?}");
}

const MAIN: &str = r#"export const register = on => {
  on('session.start', async ($, e, next) => {
    await $.command.register({ name: `${$.plugin.name}-open`, description: 'Opens main' })
    await $.command.register({ name: `${$.plugin.name}-close`, description: 'Closes main' })
    return next(e)
  })
  on('command.run', { command: 'NAME-open' }, async $ => { await $.ui.open({ id: 'main', title: $.plugin.name }); return { text: 'ok' } })
  on('command.run', { command: 'NAME-close' }, async $ => { await $.ui.close({ id: 'main' }); return { text: 'ok' } })
  on('ui.render', { component: 'Pane', requestId: 'main' }, async ($, e) => {
    const { Text } = $.ui.resolve(e)
    return <Text>{$.plugin.name}</Text>
  })
}"#;

#[test]
fn two_mods_panes_of_one_id_draw_and_close_apart() {
    let (one, two) = (MAIN.replace("NAME", "one"), MAIN.replace("NAME", "two"));
    let set = start(&[("one", &one), ("two", &two)]);
    let (_c, _) = set.host.ui_connect("desktop", None);
    set.host.session_start(&set.scope(), "desktop", true);
    set.host.settle();
    set.command("one-open");
    set.command("two-open");
    set.wait("both drawn", |s| {
        ["one", "two"].iter().all(|m| {
            s.pane_frames(m)
                .last()
                .is_some_and(|f| f["data"]["tree"]["children"] == json!([m]))
        })
    });
    set.command("one-close");
    set.wait("one closed", |s| {
        s.pane_frames("one")
            .last()
            .is_some_and(|f| f["data"]["closed"] == true)
    });
    set.host.settle();
    assert!(
        !set.pane_frames("two")
            .iter()
            .any(|f| f["data"]["closed"] == true),
        "closing one's main closed two's"
    );
    let two = set
        .host
        .mods()
        .into_iter()
        .find(|m| m.name == "two")
        .unwrap();
    assert_eq!(
        json!(two.panes),
        json!([{"id": "main", "title": "two", "isShown": true}]),
        "closing one's main took two's drawing"
    );
}

#[test]
fn ui_open_options_reach_the_clients_and_the_person_closes_a_pane() {
    let set = start(&[
        ("press", PRESS),
        (
            "keep",
            r#"let keep = false
export const register = on => {
  on('ui.close', async ($, e, next) => (e.origin && e.origin.kind === 'person' && keep ? { deny: 'kept' } : next(e)))
  on('command.run', { command: 'keep' }, async $ => { keep = true; return { text: 'ok' } })
  on('command.run', { command: 'let' }, async $ => { keep = false; return { text: 'ok' } })
  on('session.start', async ($, e, next) => { await $.command.register({ name: 'keep', description: 'Keeps panes' }); await $.command.register({ name: 'let', description: 'Lets them go' }); return next(e) })
}"#,
        ),
    ]);
    let (_c, _) = set.host.ui_connect("terminal", Some(100));
    set.host.session_start(&set.scope(), "terminal", true);
    set.host.settle();
    set.command("open");
    set.wait("drawn", |s| {
        s.pane_frames("press")
            .iter()
            .any(|f| f["data"]["tree"].is_object())
    });
    let props = set.pane_frames("press").last().unwrap()["data"]["props"].clone();
    assert_eq!(props["focus"], true, "{props}");
    assert_eq!(props["closeOnEscape"], true, "{props}");
    assert_eq!(props["holdToasts"], true, "{props}");
    assert_eq!(props["rows"], 8, "{props}");
    assert_eq!(props["columns"], 50, "{props}");
    assert_eq!(props["placement"], "inline", "{props}");
    // A hook refuses the person's close: the pane stays.
    set.command("keep");
    let err = match set.host.ui_event("press", "close", json!({"id": "main"})) {
        Err(err) => err,
        Ok(v) => panic!("{v:?} {:?}", set.notices.lock().unwrap()),
    };
    assert_eq!(err, (403, "kept".to_string()));
    // Allowed, it closes; then it is no pane at all.
    set.command("let");
    set.host
        .ui_event("press", "close", json!({"id": "main"}))
        .unwrap();
    set.wait("closed by the person", |s| {
        s.pane_frames("press")
            .last()
            .is_some_and(|f| f["data"]["closed"] == true)
    });
    let err = set
        .host
        .ui_event("press", "close", json!({"id": "main"}))
        .unwrap_err();
    assert_eq!(err.0, 404, "{err:?}");
}

#[test]
fn two_terminals_of_different_widths_each_get_their_own_tree() {
    let set = start(&[(
        "wide",
        r#"export const register = on => {
  on('ui.render', { component: 'AbovePrompt' }, async ($, e) => {
    const { Text } = $.ui.resolve(e)
    return <Text>{e.viewport.columns}</Text>
  })
}"#,
    )]);
    let (narrow, _) = set.host.ui_connect("terminal", Some(90));
    let (_wide, _) = set.host.ui_connect("terminal", Some(170));
    set.host.session_start(&set.scope(), "terminal", true);
    let widths = |s: &Set| -> Vec<(Value, Value)> {
        s.frames
            .lock()
            .unwrap()
            .iter()
            .filter(|f| f["event"] == "mod.ui" && f["data"]["component"] == "AbovePrompt")
            .map(|f| {
                (
                    f["data"]["columns"].clone(),
                    f["data"]["tree"]["children"][0].clone(),
                )
            })
            .collect()
    };
    set.wait("both widths", |s| {
        let w = widths(s);
        w.contains(&(json!(90), json!("90"))) && w.contains(&(json!(170), json!("170")))
    });
    // Each client takes its own width's frame alone.
    let frame = set
        .frames
        .lock()
        .unwrap()
        .iter()
        .find(|f| f["data"]["columns"] == 170)
        .cloned()
        .unwrap();
    assert!(!set.host.frame_is_for(narrow, &frame));
    // The narrow one resizes: its snapshot goes to it alone, and its
    // sites draw at the new width.
    assert!(set.host.ui_resize(narrow, 120));
    set.wait("the resize", |s| {
        let frames = s.frames.lock().unwrap();
        frames
            .iter()
            .any(|f| f["client"] == narrow && f["event"] == "mod.list")
            && frames
                .iter()
                .any(|f| f["data"]["tree"]["children"][0] == "120")
    });
    let frame = set
        .frames
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|f| f["data"]["columns"] == 120)
        .cloned()
        .unwrap();
    assert!(set.host.frame_is_for(narrow, &frame));
}

#[test]
fn a_mod_raises_five_toasts_a_second_at_most() {
    let set = start(&[(
        "loud",
        r#"export const register = on => {
  on('session.start', async ($, e, next) => {
    let refused = ''
    for (let i = 0; i < 6; i++) {
      try { await $.ui.toast(`t${i}`) } catch (err) { refused = String(err.message) }
    }
    await $.ui.status(refused)
    return next(e)
  })
}"#,
    )]);
    let (_c, _) = set.host.ui_connect("desktop", None);
    set.host.session_start(&set.scope(), "desktop", true);
    let status = set.frames_when("mod.status", |f| !f.is_empty());
    assert!(
        status[0]["data"]["text"]
            .as_str()
            .unwrap()
            .contains("5 toasts a second"),
        "{status:?}"
    );
    assert_eq!(set.frames_when("mod.toast", |f| f.len() >= 5).len(), 5);
}

#[test]
fn a_mod_holds_eight_panes_at_most() {
    let set = start(&[(
        "many",
        r#"export const register = on => {
  on('session.start', async ($, e, next) => {
    const said = []
    for (let i = 0; i < 9; i++) {
      try { await $.ui.open({ id: `p${i}`, title: `P${i}` }); said.push('ok') } catch (err) { said.push(String(err.message)) }
    }
    // Reopening one it holds is no new pane.
    try { await $.ui.open({ id: 'p0', title: 'again' }); said.push('ok') } catch (err) { said.push(String(err.message)) }
    await $.ui.status(JSON.stringify(said))
    return next(e)
  })
}"#,
    )]);
    let (_c, _) = set.host.ui_connect("desktop", None);
    set.host.session_start(&set.scope(), "desktop", true);
    let status = set.frames_when("mod.status", |f| !f.is_empty());
    let said: Vec<String> =
        serde_json::from_str(status[0]["data"]["text"].as_str().unwrap()).unwrap();
    assert_eq!(said[..8], vec!["ok".to_string(); 8][..], "{said:?}");
    assert!(said[8].contains("8 panes at most"), "{said:?}");
    assert_eq!(said[9], "ok", "{said:?}");
}

#[test]
fn a_reload_does_not_reset_a_mods_toast_rate() {
    let set = start(&[(
        "loud",
        r#"export const register = on => {
  on('session.start', async ($, e, next) => {
    await $.command.register({ name: 'toast', description: 'Toasts' })
    return next(e)
  })
  on('command.run', { command: 'toast' }, async $ => {
    try { await $.ui.toast('t'); return { text: 'ok' } } catch (err) { return { text: String(err.message) } }
  })
}"#,
    )]);
    let (_c, _) = set.host.ui_connect("desktop", None);
    set.host.session_start(&set.scope(), "desktop", true);
    set.host.settle();
    for _ in 0..5 {
        assert_eq!(set.command("toast"), "ok");
    }
    set.host.reload("loud").unwrap();
    set.host.settle();
    assert!(
        set.command("toast").contains("5 toasts a second"),
        "a reload reset the rate"
    );
}

#[test]
fn a_links_press_hands_its_address_to_the_function() {
    let set = start(&[(
        "links",
        r#"export const register = on => {
  on('session.start', async ($, e, next) => { await $.ui.open({ id: 'l', title: 'L' }); return next(e) })
  on('ui.render', { component: 'Pane', requestId: 'l' }, async ($, e) => {
    const { Link } = $.ui.resolve(e)
    return <Link href="https://example.test/a" label="a" onLinkPress={(x) => $.ui.status(`pressed ${x.value}`)} />
  })
}"#,
    )]);
    let (_c, _) = set.host.ui_connect("desktop", None);
    set.host.session_start(&set.scope(), "desktop", true);
    set.wait("drawn", |s| {
        s.last_tree("desktop", "Pane", "l")
            .is_some_and(|t| t.is_object())
    });
    let handle =
        set.last_tree("desktop", "Pane", "l").unwrap()["props"]["onLinkPress"]["handle"].clone();
    set.host
        .ui_event(
            "links",
            "press",
            json!({"requestId": "l", "element": handle, "value": "https://example.test/a"}),
        )
        .unwrap();
    let status = set.frames_when("mod.status", |f| !f.is_empty());
    assert_eq!(status[0]["data"]["text"], "pressed https://example.test/a");
    // Any other value is refused before the mod hears it.
    for value in [
        json!("https://other.test/"),
        json!("file:///etc/passwd"),
        json!(format!("https://example.test/{}", "a".repeat(2100))),
        json!(7),
    ] {
        let err = set
            .host
            .ui_event(
                "links",
                "press",
                json!({"requestId": "l", "element": handle, "value": value}),
            )
            .unwrap_err();
        assert_eq!(err.0, 400, "{value}: {err:?}");
    }
    let err = set
        .host
        .ui_event(
            "links",
            "input",
            json!({"requestId": "l", "element": handle, "value": "x", "kind": "bogus"}),
        )
        .unwrap_err();
    assert_eq!(err.0, 400, "{err:?}");
    // An input names its kind: none is refused too.
    let err = set
        .host
        .ui_event(
            "links",
            "input",
            json!({"requestId": "l", "element": handle, "value": "x"}),
        )
        .unwrap_err();
    assert_eq!(err.0, 400, "{err:?}");
}

#[test]
fn a_viewport_is_sent_only_where_it_was_measured() {
    let set = start(&[(
        "vp",
        r#"export const register = on => {
  on('ui.render', { component: 'AbovePrompt' }, async ($, e) => {
    const { Text } = $.ui.resolve(e)
    return <Text>{e.viewport === undefined ? 'none' : `${e.viewport.columns} ${e.viewport.rows === undefined ? 'no rows' : 'rows'} ${e.viewport.isFullscreen}`}</Text>
  })
}"#,
    )]);
    let (_d, _) = set.host.ui_connect("desktop", None);
    let (_t, _) = set.host.ui_connect("terminal", Some(90));
    set.host.session_start(&set.scope(), "terminal", true);
    set.wait("both drawn", |s| {
        s.last_tree("desktop", "AbovePrompt", "s1")
            .is_some_and(|t| t.is_object())
            && s.last_tree("terminal", "AbovePrompt", "s1")
                .is_some_and(|t| t.is_object())
    });
    let text = |surface| set.last_tree(surface, "AbovePrompt", "s1").unwrap()["children"].clone();
    assert_eq!(text("desktop"), json!(["none"]));
    assert_eq!(text("terminal"), json!(["90 no rows true"]));
}

#[test]
fn an_event_must_match_the_prop_that_holds_its_handle() {
    let set = start(&[(
        "kinds",
        r#"export const register = on => {
  on('session.start', async ($, e, next) => { await $.ui.open({ id: 'k', title: 'K' }); return next(e) })
  on('ui.render', { component: 'Pane', requestId: 'k' }, async ($, e) => {
    const { Box, Button, Input, Select } = $.ui.resolve(e)
    return <Box>
      <Button label="b" onPress={() => $.ui.status('pressed')} />
      <Input label="i" onInput={(x) => $.ui.status(`typed ${x.value}`)} />
      <Select label="s" options={[{ value: 'a', label: 'A' }]} onSelect={(x) => $.ui.status(`chose ${x.value}`)} />
      <Input label="j" onSubmit={(x) => $.ui.status(`sent ${x.value}`)} />
    </Box>
  })
}"#,
    )]);
    let (_c, _) = set.host.ui_connect("desktop", None);
    set.host.session_start(&set.scope(), "desktop", true);
    set.wait("drawn", |s| {
        s.last_tree("desktop", "Pane", "k")
            .is_some_and(|t| t.is_object())
    });
    let tree = set.last_tree("desktop", "Pane", "k").unwrap();
    let press = tree["children"][0]["props"]["onPress"]["handle"].clone();
    let input = tree["children"][1]["props"]["onInput"]["handle"].clone();
    let select = tree["children"][2]["props"]["onSelect"]["handle"].clone();
    let submit = tree["children"][3]["props"]["onSubmit"]["handle"].clone();
    // An event of another kind than its handle's prop, or an input or a
    // select with no string value, is refused before the mod hears it.
    for (kind, body) in [
        ("press", json!({"element": input})),
        ("press", json!({"element": select})),
        (
            "input",
            json!({"element": press, "kind": "change", "value": "x"}),
        ),
        (
            "input",
            json!({"element": select, "kind": "change", "value": "x"}),
        ),
        ("select", json!({"element": press, "value": "a"})),
        ("select", json!({"element": input, "value": "a"})),
        (
            "input",
            json!({"element": input, "kind": "change", "value": 7}),
        ),
        ("input", json!({"element": input, "kind": "submit"})),
        ("select", json!({"element": select})),
        // An input's kind picks its function: a change an `onInput`, a
        // submit an `onSubmit`.
        (
            "input",
            json!({"element": submit, "kind": "change", "value": "x"}),
        ),
        (
            "input",
            json!({"element": input, "kind": "submit", "value": "x"}),
        ),
    ] {
        let mut body = body;
        body["requestId"] = json!("k");
        let err = set.host.ui_event("kinds", kind, body.clone()).unwrap_err();
        assert_eq!(err.0, 400, "{kind} {body}: {err:?}");
    }
    set.host
        .ui_event(
            "kinds",
            "select",
            json!({"requestId": "k", "element": select, "value": "a"}),
        )
        .unwrap();
    let status = set.frames_when("mod.status", |f| !f.is_empty());
    assert_eq!(status[0]["data"]["text"], "chose a");
}

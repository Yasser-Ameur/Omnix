//! The terminal client's input and transcript tests, one per behaviour,
//! driving `App` through keys and log items as the real loop does,
//! and the proof captures: each item drawn from log items at 160 and 100
//! columns, written under `$OMNIX_TUI_PROOF_DIR` when it is set.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::{Value, json};

use crate::tui::app::{App, Command, Picker, RewindPicker};
use crate::tui::client::Outgoing;
use crate::tui::history::History;
use crate::tui::rewind::{self, Cut};
use crate::tui::transcript::ServerEvent;

fn key(code: KeyCode) -> KeyEvent {
    key_with(code, KeyModifiers::NONE)
}

fn key_with(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    }
}

fn app() -> App {
    App::new_with_shimmer("s1".into(), true, KeyCode::F(5), false)
}

fn type_text(app: &mut App, text: &str) -> Vec<Command> {
    text.chars()
        .filter_map(|c| app.on_key(key(KeyCode::Char(c))))
        .collect()
}

fn submit(app: &mut App, text: &str) -> Option<Command> {
    type_text(app, text);
    app.on_key(key(KeyCode::Enter))
}

fn event(kind: &str, data: Value) -> ServerEvent {
    ServerEvent::parse(kind, &data.to_string()).unwrap()
}

fn apply(app: &mut App, kind: &str, data: Value) {
    app.on_server_event(&event(kind, data));
}

/// The screen as text, one string per row, trailing spaces trimmed; an
/// OSC 8 cell's escape bytes are kept, so a capture shows where a link is.
fn screen(app: &App, width: u16, height: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| app.render(frame)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    (0..height)
        .map(|y| {
            let mut row = String::new();
            for x in 0..width {
                row.push_str(buffer[(x, y)].symbol());
            }
            row.trim_end().to_string()
        })
        .collect()
}

fn shows(app: &App, width: u16, height: u16, needle: &str) -> bool {
    screen(app, width, height)
        .iter()
        .any(|row| row.contains(needle))
}

fn tree() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src").join("main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(dir.path().join("README.md"), "# demo\n").unwrap();
    std::fs::write(dir.path().join("tool.exe"), "MZ").unwrap();
    dir
}

/// A `turn.guard` item is one notice line on the screen, in the
/// words of the desktop's `guardText` (`dev/diff_test.mjs`), its tokens
/// said as not counted yet when the item carries none.
#[test]
fn a_usage_guard_trip_is_one_notice_line_in_the_desktops_words() {
    let mut app = app();
    apply(
        &mut app,
        "turn.guard",
        json!({"provider": "claude_code", "window": "five_hour", "from": 10.0, "to": 60.4, "tokens_in_window": 1500}),
    );
    apply(
        &mut app,
        "turn.guard",
        json!({"provider": "claude_code", "window": "seven_day", "from": 10.0, "to": 60.4, "tokens_in_window": null}),
    );
    assert!(shows(
        &app,
        120,
        20,
        "Quota moved from 10% to 60% on claude_code while this turn used 1500 tokens"
    ));
    assert!(shows(
        &app,
        120,
        20,
        "Quota moved from 10% to 60% on claude_code, the turn's tokens not counted yet"
    ));
}

/// A `monitor.event` item is one muted line per batch,
/// its count and first line, in the words of the desktop's `monitorText`
/// (`dev/diff_test.mjs`), never a message.
#[test]
fn a_monitor_event_is_one_muted_line_in_the_desktops_words() {
    let mut app = app();
    apply(
        &mut app,
        "monitor.event",
        json!({"monitor": "mon-3", "description": "the build", "lines": ["BUILD FAILED", "exit 2"], "ended": false}),
    );
    apply(
        &mut app,
        "monitor.event",
        json!({"monitor": "mon-3", "lines": ["[monitor mon-3 exited with code 0 after 2 events]"], "ended": true}),
    );
    assert!(shows(&app, 120, 20, "monitor mon-3: 2 lines: BUILD FAILED"));
    assert!(shows(
        &app,
        120,
        20,
        "monitor mon-3: 1 line: [monitor mon-3 exited with code 0 after 2 events]"
    ));
    assert!(!shows(&app, 120, 20, "exit 2"));
    assert!(matches!(
        event("monitor.event", json!({"monitor": "mon-3", "lines": ["x"]})),
        ServerEvent::Notice { .. }
    ));
}

/// The guard's approval card says the server's reason, in the
/// desktop's words, and offers no "for the session" (`dev/diff_test.mjs`).
#[test]
fn a_guard_approval_shows_its_reason_and_offers_no_session_choice() {
    let mut app = app();
    apply(
        &mut app,
        "approval.needed",
        json!({
            "approval_id": "a1", "tool_call_id": "guard-1", "name": "guard", "kind": "guard",
            "input": {"provider": "claude_code", "window": "five_hour", "from": 10.0, "to": 60.0, "tokens_in_window": null},
            "reason": "quota moved 50 points while this run's tokens not known yet; continue?",
        }),
    );
    assert!(shows(&app, 100, 24, "Go on?"));
    // The reason wraps in the 64 column box: its words, row by row.
    assert!(shows(&app, 100, 24, "quota moved 50 points"));
    assert!(shows(&app, 100, 24, "continue?"));
    assert!(!shows(&app, 100, 24, "for the session"));
    assert!(
        app.on_key(key(KeyCode::Char('s'))).is_none(),
        "s is no choice here"
    );
}

/// The hold at 80 and the harder ask at 95 read as cards too, each
/// with its own reason and no session choice.
#[test]
fn the_hold_and_the_refuse_cards_show_their_reason_and_ignore_s() {
    let cases = [
        (
            json!({"provider": "claude_code", "window": "five_hour", "percent": 85.0, "hold": true}),
            "claude_code's five_hour window is at 85 percent; start this turn?",
            "at 85 percent",
        ),
        (
            json!({"provider": "claude_code", "window": "seven_day", "percent": 97.0, "hold": true}),
            "claude_code's seven_day window is at 97 percent, past the 95 percent line; start this turn anyway?",
            "past the 95",
        ),
    ];
    for (input, reason, words) in cases {
        let mut app = app();
        apply(
            &mut app,
            "approval.needed",
            json!({
                "approval_id": "a1", "tool_call_id": "guard-1", "name": "guard", "kind": "guard",
                "input": input, "reason": reason,
            }),
        );
        assert!(shows(&app, 100, 24, "Go on?"));
        assert!(shows(&app, 100, 24, words), "{reason}");
        assert!(shows(&app, 100, 24, "Yes, this once"));
        assert!(!shows(&app, 100, 24, "for the session"));
        assert!(app.on_key(key(KeyCode::Char('s'))).is_none());
        assert!(shows(&app, 100, 24, "Go on?"), "s closed the card");
    }
}

/// A key's release (crossterm sends one for every key on Windows) types
/// nothing and runs nothing.
#[test]
fn a_key_release_does_nothing() {
    let mut app = app();
    let release = KeyEvent {
        code: KeyCode::Char('x'),
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Release,
        state: KeyEventState::NONE,
    };
    assert_eq!(app.on_key(release), None);
    assert_eq!(app.input.text(), "");
    type_text(&mut app, "x");
    let enter = KeyEvent {
        kind: KeyEventKind::Release,
        ..key(KeyCode::Enter)
    };
    assert_eq!(app.on_key(enter), None);
    assert_eq!(app.input.text(), "x");
}

/// `@` opens a completion popup over the session folder's files,
/// fuzzy on the typed tail; Tab inserts `@path`, Esc closes it keeping the
/// text, and a send attaches each `@path` as the desktop attaches a dropped
/// file, the text kept as typed.
#[test]
fn at_opens_a_file_popup_and_a_send_attaches_the_files() {
    let dir = tree();
    let mut app = app();
    app.set_cwd(dir.path().to_path_buf());
    assert_eq!(type_text(&mut app, "look at @"), [Command::LoadFiles]);
    app.files = Some(crate::tui::files::walk(dir.path()));
    type_text(&mut app, "mai");
    assert_eq!(app.at_rows(), ["src/main.rs"]);
    assert!(shows(&app, 100, 20, "@src/main.rs"));
    // Each row says what it would go as, and a hint closes
    // the popup.
    assert!(shows(&app, 100, 20, "text"));
    assert!(shows(
        &app,
        100,
        20,
        "tab or enter to insert it, esc to close"
    ));
    app.on_key(key(KeyCode::Tab));
    assert_eq!(app.input.text(), "look at @src/main.rs ");
    type_text(&mut app, "and @");
    assert!(!app.at_rows().is_empty());
    app.on_key(key(KeyCode::Esc));
    assert!(app.at_rows().is_empty(), "esc closes the popup");
    assert_eq!(app.input.text(), "look at @src/main.rs and @");
    app.on_key(key(KeyCode::Backspace));
    let Some(Command::SendTurn(turn)) = app.on_key(key(KeyCode::Enter)) else {
        panic!("no turn sent");
    };
    assert_eq!(turn.text, "look at @src/main.rs and ", "the text as typed");
    // Checked, not read: the send's own thread reads them.
    assert!(turn.attachments.is_empty());
    assert_eq!(turn.files.len(), 1);
    assert_eq!(turn.files[0].name, "main.rs");
    let mut sent = turn.clone();
    sent.attachments = crate::tui::files::read_all(&turn.files).unwrap();
    assert_eq!(
        crate::tui::client::outgoing_body(&sent)["attachments"][0]["name"],
        "main.rs"
    );
    // Enter on the popup inserts the path; a file the desktop refuses is
    // then said on the next Enter, and nothing goes.
    assert_eq!(submit(&mut app, "run @tool.exe"), None);
    assert_eq!(app.input.text(), "run @tool.exe ");
    assert_eq!(app.on_key(key(KeyCode::Enter)), None);
    assert_eq!(
        app.last_message.as_deref(),
        Some("@tool.exe: only png, jpeg, gif and webp images or text files")
    );
    assert_eq!(app.input.text(), "run @tool.exe ");
}

/// `!` runs the rest in the session's terminal (never a turn), a
/// second line waits for the first, the logged `shell` item draws the
/// card, and `!!` sends its output to the model, as a steer while a turn
/// runs.
#[test]
fn a_bang_line_runs_in_the_terminal_and_bang_bang_sends_its_output() {
    let mut app = app();
    assert_eq!(
        submit(&mut app, "!cargo --version"),
        Some(Command::Shell("cargo --version".into()))
    );
    assert!(shows(&app, 100, 20, "Running ! cargo --version"));
    assert_eq!(submit(&mut app, "!ls"), None);
    assert_eq!(
        app.last_message.as_deref(),
        Some("A ! line is still running; esc stops it")
    );
    // `!!` waits for the running line, and a line still
    // running after 10 s says Esc stops a shell left waiting.
    app.input.clear();
    assert_eq!(submit(&mut app, "!!"), None);
    assert_eq!(
        app.last_message.as_deref(),
        Some("A ! line is still running; !! sends its output once it ends")
    );
    app.input.clear();
    app.shell_since = Some(std::time::Instant::now() - crate::tui::app::SHELL_HINT_AFTER);
    assert!(shows(&app, 120, 20, "Still running after 10 s"));
    assert_eq!(app.on_key(key(KeyCode::Esc)), Some(Command::StopShell));
    app.shell_running = None;
    app.input.clear();
    apply(
        &mut app,
        "shell",
        json!({"command": "cargo --version", "output": "cargo 1.90.0\n", "exit_code": 0}),
    );
    assert!(shows(&app, 100, 20, "! cargo --version"));
    assert!(shows(&app, 100, 20, "\u{23bf} cargo 1.90.0"));
    let Some(Command::SendTurn(turn)) = submit(&mut app, "!!") else {
        panic!("!! sent nothing");
    };
    assert_eq!(
        turn.text,
        "Output of !cargo --version (exit 0):\n```\ncargo 1.90.0\n```"
    );
    apply(&mut app, "user", json!({"text": "go"}));
    assert!(matches!(submit(&mut app, "!!"), Some(Command::Steer(..))));
    // A newer line's card as its thread returned it wins over the log's
    // older one: its item may not be back yet.
    app.input.clear();
    apply(&mut app, "turn.done", json!({}));
    app.last_card = Some(crate::tui::app::ShellCard {
        command: "pwd".into(),
        output: "/w\n".into(),
        exit_code: Some(0),
    });
    let Some(Command::SendTurn(turn)) = submit(&mut app, "!!") else {
        panic!("!! sent nothing");
    };
    assert_eq!(turn.text, "Output of !pwd (exit 0):\n```\n/w\n```");
    app.begin_resume("s2".into());
    assert_eq!(app.last_card, None);
}

/// Up walks this session's sent prompts, Ctrl+Up every session's;
/// a submitted line is recorded; Ctrl+S stashes the draft and restores it;
/// `/history` lists by frecency and Enter puts the pick in the composer.
#[test]
fn history_walks_this_sessions_prompts_and_ctrl_s_stashes_the_draft() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app();
    app.history = History::load(home.path());
    app.history.push("from another session", "s2", 1).unwrap();
    submit(&mut app, "first");
    submit(&mut app, "second");
    app.history
        .push("newest elsewhere", "s3", i64::MAX / 2)
        .unwrap();
    app.on_key(key(KeyCode::Up));
    assert_eq!(app.input.text(), "second");
    app.on_key(key(KeyCode::Up));
    assert_eq!(app.input.text(), "first");
    app.on_key(key_with(KeyCode::Up, KeyModifiers::CONTROL));
    assert_eq!(app.input.text(), "newest elsewhere");
    app.on_key(key_with(KeyCode::Down, KeyModifiers::CONTROL));
    assert_eq!(app.input.text(), "");
    let file = std::fs::read_to_string(home.path().join("history.jsonl")).unwrap();
    assert!(file.contains(r#""text":"second","session":"s1""#), "{file}");

    type_text(&mut app, "half a thought");
    app.on_key(key_with(KeyCode::Char('s'), KeyModifiers::CONTROL));
    assert_eq!(app.input.text(), "");
    assert!(app.footer_extras().contains("stash: 1 draft"));
    app.on_key(key_with(KeyCode::Char('s'), KeyModifiers::CONTROL));
    assert_eq!(app.input.text(), "half a thought");
    app.input.clear();

    submit(&mut app, "third");
    submit(&mut app, "second");
    assert_eq!(submit(&mut app, "/history"), None);
    let picker = app.history_popup.clone().unwrap();
    assert_eq!(picker.rows[0].1, "second", "sent most often");
    assert!(shows(&app, 100, 24, "1. second"));
    app.on_key(key(KeyCode::Enter));
    assert_eq!(app.input.text(), "second");
}

/// While a turn runs, Enter steers (a `Steering` line until the
/// logged steer replaces it) and Tab queues (a `Queued` row, sent when the
/// turn ends on its own); a Stop hands every untaken steer and the queue
/// back into the composer.
#[test]
fn enter_steers_and_tab_queues_and_a_stop_hands_them_back() {
    let mut app = app();
    apply(&mut app, "user", json!({"text": "fix the tests"}));
    assert!(app.status.is_running());
    assert!(shows(&app, 100, 20, "Enter to steer, Tab to queue"));
    assert_eq!(
        submit(&mut app, "also the docs"),
        Some(Command::Steer("also the docs".into(), None))
    );
    assert!(shows(&app, 100, 20, "Steering also the docs"));
    apply(
        &mut app,
        "user",
        json!({"text": "also the docs", "steer": true}),
    );
    assert!(!shows(&app, 100, 20, "Steering also the docs"));
    assert!(shows(&app, 100, 20, "\u{203a} also the docs"));

    type_text(&mut app, "then commit");
    assert_eq!(app.on_key(key(KeyCode::Tab)), None);
    assert_eq!(app.queue, ["then commit"]);
    assert!(shows(&app, 100, 20, "Queued then commit"));
    apply(&mut app, "turn.done", json!({"stop": {"type": "end_turn"}}));
    assert_eq!(
        std::mem::take(&mut app.outbox),
        [Command::SendTurn(Outgoing::plain("then commit", None))]
    );
    assert!(app.queue.is_empty());

    // A Stop: the queue and the steer never taken come back, one per line.
    apply(&mut app, "user", json!({"text": "then commit"}));
    submit(&mut app, "steer me");
    type_text(&mut app, "queued one");
    app.on_key(key(KeyCode::Tab));
    type_text(&mut app, "typed");
    assert_eq!(
        app.on_key(key_with(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(Command::Abort)
    );
    apply(
        &mut app,
        "turn.done",
        json!({"stop": {"type": "other", "reason": "aborted"}}),
    );
    assert_eq!(app.input.text(), "steer me\nqueued one\ntyped");
    assert!(app.outbox.is_empty());

    // A steer the turn ended before (its 409) joins the queue and goes.
    app.input.clear();
    app.steer_refused("late words");
    assert_eq!(
        std::mem::take(&mut app.outbox),
        [Command::SendTurn(Outgoing::plain("late words", None))]
    );
}

fn session_log() -> Vec<Value> {
    let rows = [
        json!({"item": "session", "data": {"cwd": "/w"}}),
        json!({"item": "user", "data": {"text": "first question"}}),
        json!({"item": "checkpoint.files", "data": {"turn": "t1", "files": ["a.rs"]}}),
        json!({"item": "turn.done", "data": {}}),
        json!({"item": "user", "data": {"text": "second question"}}),
        json!({"item": "checkpoint.files", "data": {"turn": "t2", "files": ["b.rs", "c.rs"]}}),
        json!({"item": "turn.done", "data": {}}),
    ];
    rows.into_iter()
        .enumerate()
        .map(|(i, mut row)| {
            row["seq"] = json!(i + 1);
            row
        })
        .collect()
}

/// Esc Esc on an idle session lists the session's messages newest
/// first; choosing one forks just before it and puts it back.
#[test]
fn esc_esc_lists_the_messages_and_a_pick_forks_before_it() {
    let mut app = app();
    app.on_key(key(KeyCode::Esc));
    assert_eq!(app.on_key(key(KeyCode::Esc)), Some(Command::OpenBacktrack));
    // What `mod.rs` builds from the paged log.
    let rows: Vec<(String, Cut)> = rewind::messages(&session_log())
        .into_iter()
        .map(|c| (rewind::label(&c.text), c))
        .collect();
    app.backtrack = Some(Picker::new("edit a previous message", rows));
    assert!(shows(&app, 100, 24, "1. second question"));
    assert!(
        rewind::backtrack_picker(&session_log()).is_some_and(|p| p.notes[0] == "the last message")
    );
    assert!(shows(&app, 100, 24, "2. first question"));
    // An open picker takes every key: nothing lands in the composer.
    app.on_key(key(KeyCode::Char('x')));
    assert_eq!(app.input.text(), "");
    assert!(app.backtrack.is_some());
    app.on_key(key(KeyCode::Down));
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        Some(Command::ForkCut(Cut {
            at: 1,
            text: "first question".into()
        }))
    );
    assert!(app.backtrack.is_none());
}

/// `/copy` copies the last reply, `/copy 2` the one before it, and
/// a URL in the transcript is an OSC 8 link where the terminal takes it.
#[test]
fn slash_copy_takes_the_nth_reply_and_urls_are_links() {
    let mut app = app();
    assert_eq!(submit(&mut app, "/copy"), None);
    assert_eq!(app.last_message.as_deref(), Some("No reply to copy yet"));
    for text in ["First answer.", "See https://example.com/docs for more."] {
        apply(&mut app, "text.delta", json!({"text": text}));
        apply(
            &mut app,
            "assistant",
            json!({"role": "assistant", "content": [{"type": "text", "text": text}]}),
        );
        apply(&mut app, "turn.done", json!({"stop": {"type": "end_turn"}}));
    }
    assert_eq!(
        submit(&mut app, "/copy"),
        Some(Command::Copy {
            text: "See https://example.com/docs for more.".into(),
            label: "the last reply".into()
        })
    );
    assert_eq!(
        submit(&mut app, "/copy 2"),
        Some(Command::Copy {
            text: "First answer.".into(),
            label: "reply 2 back".into()
        })
    );
    assert_eq!(submit(&mut app, "/copy 3"), None);
    assert_eq!(
        app.last_message.as_deref(),
        Some("There is no reply 3 back")
    );
    app.osc8 = true;
    assert!(shows(
        &app,
        100,
        20,
        "\u{1b}]8;;https://example.com/docs\u{1b}\\https://example.com/docs\u{1b}]8;;\u{1b}\\"
    ));
}

/// A live approval, a live error and another session's turn
/// ending notify; a replay never does, and `/notify off` stops them.
#[test]
fn notifications_fire_for_live_attention_only_and_notify_off_stops_them() {
    let mut app = app();
    app.notify_on = true;
    app.live = false;
    apply(
        &mut app,
        "approval.needed",
        json!({"approval_id": "a", "tool_call_id": "c1", "name": "run_command", "input": {"command": ["ls"]}}),
    );
    assert!(app.outbox.is_empty(), "a replay notifies no one");
    app.live = true;
    apply(
        &mut app,
        "approval.needed",
        json!({"approval_id": "a", "tool_call_id": "c2", "name": "run_command", "input": {"command": ["ls"]}}),
    );
    apply(
        &mut app,
        "error",
        json!({"message": "the API key was refused"}),
    );
    apply(
        &mut app,
        "error",
        json!({"message": "a hook line", "hook": true}),
    );
    app.on_rows(
        &[json!({"id": "s9", "state": "running", "title": "Refactor the parser"})],
        true,
    );
    app.on_rows(
        &[json!({"id": "s9", "state": "done", "title": "Refactor the parser"})],
        false,
    );
    assert_eq!(
        std::mem::take(&mut app.outbox),
        [
            Command::Notify("Approval needed: Run this command?".into()),
            Command::Notify("Error: the API key was refused".into()),
            Command::Notify("Refactor the parser finished its turn".into()),
        ]
    );
    apply(&mut app, "turn.done", json!({"stop": {"type": "end_turn"}}));
    assert_eq!(
        submit(&mut app, "/notify off"),
        Some(Command::SetNotify(false))
    );
    apply(&mut app, "error", json!({"message": "again"}));
    assert!(app.outbox.is_empty());
}

/// `/rewind` lists the turns, then offers conversation, code or
/// both; both undoes the chosen turn and every later one, then forks.
#[test]
fn slash_rewind_picks_a_turn_then_conversation_code_or_both() {
    let mut app = app();
    assert_eq!(submit(&mut app, "/rewind"), Some(Command::OpenRewind));
    app.rewind = rewind::rewind_picker(&session_log()).map(RewindPicker::Turns);
    assert!(shows(&app, 100, 24, "1. second question  changed 2 files"));
    assert!(shows(&app, 100, 24, "2. first question   changed 1 file"));
    app.on_key(key(KeyCode::Down));
    app.on_key(key(KeyCode::Enter));
    assert!(shows(
        &app,
        100,
        24,
        "undo the files of 2 turns, newest first"
    ));
    app.on_key(key(KeyCode::Down));
    app.on_key(key(KeyCode::Down));
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        Some(Command::Rewind {
            cut: Cut {
                at: 1,
                text: "first question".into()
            },
            undo: vec!["t2".into(), "t1".into()],
            conversation: true,
            code: true,
        })
    );
}

/// A child of the open session found on the firehose is
/// followed; its own approval opens an overlay naming it with the
/// desktop's question, answered through the child's decisions route, and
/// its result closes it.
#[test]
fn a_childs_approval_opens_an_overlay_naming_it_and_answers_the_child() {
    let mut app = app();
    app.notify_on = true;
    app.on_rows(
        &[
            json!({"id": "s1", "state": "running", "parent": null}),
            json!({"id": "c1", "state": "awaiting", "parent": "s1", "agent": "reviewer", "title": "Review the diff"}),
            json!({"id": "x9", "state": "running", "parent": "other"}),
        ],
        true,
    );
    assert_eq!(
        std::mem::take(&mut app.outbox),
        [Command::FollowChild("c1".into())]
    );
    let ask = event(
        "approval.needed",
        json!({"approval_id": "a", "tool_call_id": "k1", "name": "run_command", "input": {"command": ["cargo", "test"]}}),
    );
    app.on_child_event("c1", &ask, true);
    assert!(
        matches!(&app.outbox[..], [Command::Notify(t)] if t == "Approval needed: reviewer (Review the diff) asks: Run this command?")
    );
    assert!(shows(
        &app,
        100,
        24,
        "approval needed \u{00b7} reviewer (Review the diff)"
    ));
    assert!(shows(
        &app,
        100,
        24,
        "reviewer (Review the diff) asks: Run this command?"
    ));
    assert_eq!(
        app.on_key(key(KeyCode::Char('a'))),
        Some(Command::Decide {
            tool_call_id: "k1".into(),
            allow: true,
            remember: false,
            session: Some("c1".into()),
        })
    );
    assert!(app.overlay().is_none());
    // A replayed ask that its own result settled never opens.
    app.on_child_event("c1", &ask, false);
    app.on_child_event(
        "c1",
        &event("tool.result", json!({"id": "k1", "content": "ok"})),
        false,
    );
    assert!(app.overlay().is_none());
    // A grandchild is followed too.
    app.on_rows(
        &[json!({"id": "g1", "state": "running", "parent": "c1"})],
        false,
    );
    assert!(
        app.outbox
            .iter()
            .any(|c| *c == Command::FollowChild("g1".into()))
    );
    // A child that runs no more is let go, its approvals with it, and is
    // followed again once it runs again.
    app.outbox.clear();
    app.on_child_event("c1", &ask, true);
    app.outbox.clear();
    let row = |state: &str| json!({"id": "c1", "state": state, "parent": "s1", "agent": "reviewer", "title": "Review the diff"});
    app.on_rows(&[row("done")], false);
    assert!(app.overlay().is_none());
    assert!(app.outbox.contains(&Command::UnfollowChild("c1".into())));
    app.outbox.clear();
    app.on_rows(&[row("running")], false);
    assert_eq!(app.outbox, [Command::FollowChild("c1".into())]);
}

/// Two children whose provider numbers calls from `call_0`
/// each get their own overlay, answered in their own session, in turn.
#[test]
fn two_children_sharing_a_call_id_are_each_asked() {
    let mut app = app();
    app.on_rows(
        &[
            json!({"id": "c1", "state": "awaiting", "parent": "s1", "agent": "a"}),
            json!({"id": "c2", "state": "awaiting", "parent": "s1", "agent": "b"}),
        ],
        true,
    );
    let ask = event(
        "approval.needed",
        json!({"approval_id": "x", "tool_call_id": "call_0", "name": "run_command", "input": {"command": ["ls"]}}),
    );
    app.on_child_event("c1", &ask, true);
    app.on_child_event("c2", &ask, true);
    app.on_child_event("c1", &ask, true);
    assert_eq!(app.child_approvals.len(), 2);
    let answer = |app: &mut App| app.on_key(key(KeyCode::Char('a')));
    let first = answer(&mut app);
    let second = answer(&mut app);
    let session = |c: Option<Command>| match c {
        Some(Command::Decide { session, .. }) => session,
        other => panic!("{other:?}"),
    };
    assert_eq!(session(first).as_deref(), Some("c1"));
    assert_eq!(session(second).as_deref(), Some("c2"));
}

/// The overlay is as tall as its wrapped lines, so a long
/// child title and a long input still show every option and the hint, and
/// the open session's call asks the desktop's question with its input in
/// words, never the internal tool name.
#[test]
fn the_approval_overlay_shows_every_option_and_its_hint() {
    let mut app = app();
    let long = "Review every file the refactor touched and say what broke ".repeat(3);
    app.on_rows(
        &[json!({"id": "c1", "state": "awaiting", "parent": "s1", "agent": "reviewer", "title": long})],
        true,
    );
    let ask = event(
        "approval.needed",
        json!({"approval_id": "a", "tool_call_id": "k", "name": "run_command", "input": {"command": ["cargo", "test", "--workspace", "--all-targets", "--locked", "--", "--nocapture", "--test-threads", "1"]}}),
    );
    app.on_child_event("c1", &ask, false);
    for width in [100, 70] {
        assert!(
            shows(&app, width, 30, "3. Yes, allow for the session (s)"),
            "{width}"
        );
        assert!(
            shows(&app, width, 30, "Press enter to confirm or esc to cancel"),
            "{width}"
        );
    }
    let mut own = self::app();
    own.on_server_event(&ask);
    assert!(shows(&own, 100, 30, "Run this command?"));
    assert!(shows(&own, 100, 30, "cargo test --workspace"));
    assert!(!shows(&own, 100, 30, "run_command"));
}

fn routes() -> Vec<Value> {
    vec![json!({
        "capability": "default",
        "candidates": [{"provider": "claude_code", "model": "claude-sonnet-5-5", "efforts": ["low", "medium", "high"]}],
        "models": [
            {"provider": "claude_code", "model": "claude-sonnet-5-5", "alias": "sonnet", "efforts": ["low", "medium", "high"]},
            {"provider": "claude_code", "model": "claude-haiku-4-5", "alias": "haiku", "efforts": []},
        ],
    })]
}

/// `/model <name>` pins the session's model and `/effort <level>`
/// the next turn's effort from `GET /routes` (the model pin is
/// the session's), shown on the footer; an unknown name or level says so
/// with the list.
#[test]
fn model_pins_the_session_and_effort_the_next_turn_and_unknown_names_list_the_choices() {
    let mut app = app();
    assert_eq!(
        submit(&mut app, "/model haiku"),
        Some(Command::PinModel("haiku".into()))
    );
    app.pin_model_from(&routes(), "chat", "haiku");
    assert_eq!(
        app.last_message.as_deref(),
        Some("Model claude-haiku-4-5 for this session")
    );
    app.pin_effort_from(&routes(), "chat", "high");
    assert_eq!(
        app.last_message.as_deref(),
        Some("claude-haiku-4-5 takes no effort setting")
    );
    app.pin_model_from(&routes(), "chat", "Sonnet");
    app.pin_effort_from(&routes(), "chat", "max");
    assert_eq!(
        app.last_message.as_deref(),
        Some("Unknown effort max; claude-sonnet-5-5 takes: low, medium, high")
    );
    app.pin_effort_from(&routes(), "chat", "high");
    assert!(shows(&app, 120, 20, "next turn: claude-sonnet-5-5 high"));
    app.pin_model_from(&routes(), "chat", "gpt-9");
    assert_eq!(
        app.last_message.as_deref(),
        Some(
            "Unknown model gpt-9; this session can pick: claude-sonnet-5-5 (sonnet), claude-haiku-4-5 (haiku)"
        )
    );
    let Some(Command::SendTurn(turn)) = submit(&mut app, "go") else {
        panic!("no turn");
    };
    assert_eq!(turn.model.as_deref(), Some("claude-sonnet-5-5"));
    assert_eq!(turn.provider.as_deref(), Some("claude_code"));
    assert_eq!(turn.effort.as_deref(), Some("high"));
    let body = crate::tui::client::outgoing_body(&turn);
    assert_eq!(body["provider"], "claude_code");
    assert!(
        app.pin_model.is_some() && app.pin_effort.is_none(),
        "the model for the session, the effort for one turn"
    );
    assert!(app.footer_extras().contains("next turn: claude-sonnet-5-5"));
    assert!(!app.footer_extras().contains("high"));
}

/// At the app level: merged reads and an edit's verbs draw as the
/// desktop words them, from log items.
#[test]
fn the_grouped_rows_draw_in_the_desktops_words() {
    let mut app = app();
    for (i, path) in ["src/a.rs", "src/b.rs"].iter().enumerate() {
        apply(
            &mut app,
            "tool.call",
            json!({"id": format!("r{i}"), "name": "read_file", "input": {"path": path}}),
        );
        apply(
            &mut app,
            "tool.result",
            json!({"id": format!("r{i}"), "content": {"content": "x\n", "total_lines": 1}}),
        );
    }
    let patch = "*** Begin Patch\n*** Update File: src/a.rs\n*** Move to: src/c.rs\n@@\n-old\n+new\n*** End Patch";
    apply(
        &mut app,
        "tool.call",
        json!({"id": "p", "name": "apply_patch", "input": {"patch": patch}}),
    );
    apply(
        &mut app,
        "tool.result",
        json!({"id": "p", "content": {"applied": ["src/c.rs"], "deleted": [], "replaced": []}}),
    );
    assert!(shows(&app, 100, 20, "\u{23fa} Read 2 files  a.rs, b.rs"));
    assert!(shows(
        &app,
        100,
        20,
        "\u{23fa} Edit(src/a.rs \u{2192} src/c.rs)"
    ));
    assert!(shows(
        &app,
        100,
        20,
        "\u{23bf} Edited src/a.rs \u{2192} src/c.rs +1 -1"
    ));
}

/// The proof captures: each item drawn from log items (and, for the
/// pickers, the app state the log builds), at 160 and 100 columns.
#[test]
fn proof_captures_every_item_at_160_and_100_columns() {
    let dir = std::env::var("OMNIX_TUI_PROOF_DIR").ok();
    let mut scenes: Vec<(&str, App, &str)> = Vec::new();

    let files = tree();
    let mut at = app();
    at.set_cwd(files.path().to_path_buf());
    apply(
        &mut at,
        "user",
        json!({"text": "look at @src/main.rs", "attachments": [{"name": "main.rs", "mime": "", "path": "p", "bytes": 13}]}),
    );
    apply(&mut at, "turn.done", json!({"stop": {"type": "end_turn"}}));
    type_text(&mut at, "and @");
    at.files = Some(crate::tui::files::walk(files.path()));
    type_text(&mut at, "rea");
    scenes.push(("01-at-files", at, "Attached main.rs"));

    let mut bang = app();
    apply(
        &mut bang,
        "shell",
        json!({"command": "cargo test", "output": (1..=14).map(|n| format!("test case_{n} ... ok\n")).collect::<String>(), "exit_code": 101}),
    );
    let sent = crate::tui::shell::as_message(
        "cargo test",
        "test case_13 ... ok\ntest case_14 ... FAILED\n",
        Some(101),
    );
    apply(&mut bang, "user", json!({ "text": sent }));
    scenes.push(("02-bang-line", bang, "Failed (exit 101)"));

    let mut hist = app();
    hist.history.push("cargo test", "s1", 0).unwrap();
    hist.history.push("explain the router", "s2", 0).unwrap();
    hist.history.push("cargo test", "s1", 1).unwrap();
    submit(&mut hist, "/history");
    scenes.push(("03-history", hist, "1. cargo test"));

    let mut steer = app();
    apply(&mut steer, "user", json!({"text": "fix the failing tests"}));
    apply(
        &mut steer,
        "tool.call",
        json!({"id": "c", "name": "run_command", "input": {"command": "cargo test"}}),
    );
    submit(&mut steer, "also update the docs");
    type_text(&mut steer, "then commit");
    steer.on_key(key(KeyCode::Tab));
    scenes.push(("04-steer-queue", steer, "Steering also update the docs"));

    let mut back = app();
    for item in session_log() {
        let e = crate::tui::client::log_item_to_event(&item);
        if let Some(parsed) = ServerEvent::parse(&e.event, &e.data) {
            back.on_server_event(&parsed);
        }
    }
    let rows: Vec<_> = rewind::messages(&session_log())
        .into_iter()
        .map(|c| (rewind::label(&c.text), c))
        .collect();
    back.backtrack = Some(Picker::new("edit a previous message", rows));
    scenes.push(("05-backtrack", back, "edit a previous message"));

    let mut copy = app();
    copy.osc8 = true;
    copy.set_cwd(files.path().to_path_buf());
    apply(
        &mut copy,
        "text.delta",
        json!({"text": "Read src/main.rs and https://example.com/docs, or [the guide](https://example.com/guide)."}),
    );
    apply(
        &mut copy,
        "turn.done",
        json!({"stop": {"type": "end_turn"}}),
    );
    copy.last_message = Some("Copied the last reply (1 line)".into());
    scenes.push(("06-copy-links", copy, "Copied the last reply"));

    let mut note = app();
    note.last_message = Some("Notifications off".into());
    apply(
        &mut note,
        "approval.needed",
        json!({"approval_id": "a", "tool_call_id": "c", "name": "run_command", "input": {"command": ["git", "push"]}}),
    );
    scenes.push(("07-notify", note, "approval needed"));

    let mut rew = app();
    let first = rewind::turns(&session_log())[1].clone();
    rew.rewind = Some(RewindPicker::Mode {
        turn: first,
        selected: 2,
    });
    scenes.push(("08-rewind", rew, "undo the files, then fork"));

    let mut turns = app();
    turns.rewind = rewind::rewind_picker(&session_log()).map(RewindPicker::Turns);
    scenes.push(("08-rewind-turns", turns, "changed 2 files"));

    let mut slash = app();
    type_text(&mut slash, "/");
    scenes.push(("12-slash-popup", slash, "list the models, or /model <name>"));

    let mut esc = app();
    esc.on_key(key(KeyCode::Esc));
    scenes.push(("05-esc-hint", esc, "esc again to edit a previous message"));

    let mut unknown = app();
    unknown.pin_model_from(&routes(), "chat", "gpt-9");
    scenes.push((
        "10-model-unknown",
        unknown,
        "Unknown model gpt-9; this session can pick",
    ));

    let mut child = app();
    child.on_rows(&[json!({"id": "c1", "state": "awaiting", "parent": "s1", "agent": "reviewer", "title": "Review the diff"})], true);
    child.on_child_event("c1", &event("approval.needed", json!({"approval_id": "a", "tool_call_id": "k", "name": "apply_patch", "input": {"patch": "*** Begin Patch\n*** Add File: x\n+y\n*** End Patch"}})), true);
    scenes.push((
        "09-child-approval",
        child,
        "reviewer (Review the diff) asks: Make these edits?",
    ));

    let mut pin = app();
    pin.pin_model_from(&routes(), "chat", "sonnet");
    pin.pin_effort_from(&routes(), "chat", "high");
    scenes.push(("10-model-pin", pin, "next turn: claude-sonnet-5-5 high"));

    let mut t2 = app();
    for (i, path) in ["src/a.rs", "src/b.rs", "docs/c.md"].iter().enumerate() {
        apply(
            &mut t2,
            "tool.call",
            json!({"id": format!("r{i}"), "name": "read_file", "input": {"path": path}}),
        );
        apply(
            &mut t2,
            "tool.result",
            json!({"id": format!("r{i}"), "content": {"content": "x\ny\n", "total_lines": 2}}),
        );
    }
    apply(
        &mut t2,
        "tool.call",
        json!({"id": "g", "name": "grep_files", "input": {"pattern": "TODO"}}),
    );
    apply(
        &mut t2,
        "tool.result",
        json!({"id": "g", "content": {"matches": ["src/a.rs:3:TODO"]}}),
    );
    apply(
        &mut t2,
        "tool.call",
        json!({"id": "p", "name": "apply_patch", "input": {"patch": "*** Begin Patch\n*** Add File: notes.txt\n+one\n*** Update File: src/a.rs\n*** Move to: src/z.rs\n@@\n-x\n+y\n*** End Patch"}}),
    );
    apply(
        &mut t2,
        "tool.result",
        json!({"id": "p", "content": {"applied": [], "deleted": [], "replaced": []}}),
    );
    scenes.push(("11-t2-wording", t2, "Read 3 files  a.rs, b.rs, c.md"));

    // A parent agent's message to its child.
    let mut child = app();
    apply(&mut child, "user", json!({"text": "check the router"}));
    apply(
        &mut child,
        "turn.done",
        json!({"stop": {"type": "end_turn"}}),
    );
    apply(
        &mut child,
        "user",
        json!({"text": "also cover the 429 path", "steer": true, "from": "parent"}),
    );
    scenes.push((
        "13-from-parent",
        child,
        "also cover the 429 path (from parent)",
    ));

    // The unknown model list at 60 columns, wrapped.
    let mut narrow = app();
    narrow.pin_model_from(&routes(), "chat", "gpt-9");
    let rows = screen(&narrow, 60, 30);
    assert!(
        rows.iter()
            .any(|r| r.trim_end() == "Unknown model gpt-9; this session can pick:"),
        "{}",
        rows.join("\n")
    );
    assert!(rows.iter().any(|r| r.contains("claude-haiku-4-5 (haiku)")));
    if let Some(dir) = &dir {
        std::fs::create_dir_all(dir).unwrap();
        let path = std::path::Path::new(dir).join("10-model-unknown-60.txt");
        std::fs::write(path, rows.join("\n") + "\n").unwrap();
    }

    for (name, app, needle) in &scenes {
        for width in [160u16, 100] {
            let rows = screen(app, width, 30);
            assert!(
                rows.iter().any(|r| r.contains(needle)),
                "{name} at {width}: {needle:?} not in\n{}",
                rows.join("\n")
            );
            if let Some(dir) = &dir {
                std::fs::create_dir_all(dir).unwrap();
                let path = std::path::Path::new(dir).join(format!("{name}-{width}.txt"));
                std::fs::write(path, rows.join("\n") + "\n").unwrap();
            }
        }
    }
}

/// The slash popup is the shared box, titled `commands`,
/// with each command's description and the closing hint.
#[test]
fn the_slash_popup_has_a_title_descriptions_and_a_hint() {
    let mut app = app();
    type_text(&mut app, "/");
    assert!(shows(&app, 100, 30, "commands"));
    assert!(shows(&app, 100, 30, "list the models, or /model <name>"));
    assert!(shows(
        &app,
        100,
        30,
        "list the MCP servers, their state and tools"
    ));
    assert!(shows(
        &app,
        100,
        30,
        "tab to complete, enter to run, esc to close"
    ));
    // Nothing of the transcript shows right of the box.
    let rows = screen(&app, 160, 30);
    let top = rows.iter().find(|r| r.contains("commands")).unwrap();
    assert!(
        top.trim_end().ends_with('\u{2510}'),
        "a stale tail beside the box: {top:?}"
    );
}

/// A `!` line that ends after a `/resume` sets nothing in
/// the new session; a send that fails gives back its pins and never
/// writes over typed text.
#[test]
fn a_late_line_and_a_failed_send_lose_nothing() {
    let mut app = app();
    app.shell_running = Some("pwd".into());
    let card = crate::tui::app::ShellCard {
        command: "pwd".into(),
        output: "/w".into(),
        exit_code: Some(0),
    };
    app.begin_resume("s2".into());
    app.shell_ended("s1", Some(card.clone()), Some("boom".into()));
    assert_eq!(app.last_card, None);
    assert_eq!(app.shell_running, None);
    assert_ne!(app.last_message.as_deref(), Some("! line: boom"));
    app.shell_ended("s2", Some(card.clone()), None);
    assert_eq!(app.last_card, Some(card));

    let mut app = self::app();
    app.pin_model_from(&routes(), "chat", "Sonnet");
    app.pin_effort_from(&routes(), "chat", "low");
    let Some(Command::SendTurn(turn)) = submit(&mut app, "go") else {
        panic!("no turn");
    };
    // The model is the session's; the effort was the turn's.
    assert!(app.pin_model.is_some() && app.pin_effort.is_none());
    type_text(&mut app, "typed since");
    app.send_failed(&turn, "refused");
    assert_eq!(app.input.text(), "typed since", "typed text is kept");
    assert_eq!(
        app.pin_model.as_ref().map(|p| p.model.as_str()),
        Some("claude-sonnet-5-5")
    );
    assert_eq!(app.pin_effort.as_deref(), Some("low"));
    app.input.clear();
    app.send_failed(&turn, "refused");
    assert_eq!(app.input.text(), "go", "an empty composer gets it back");
}

/// A replayed `hook` item draws one muted row in the desktop's
/// words (event, program, outcome, the message's first line), and a
/// `system: true` user item reads `System:`, never a `›` user line.
#[test]
fn a_hook_item_draws_one_muted_row_and_a_system_turn_reads_system() {
    let mut app = app();
    apply(&mut app, "user", json!({"text": "run the tests"}));
    apply(
        &mut app,
        "hook",
        json!({"event": "Stop", "type": "command", "command": "lint.sh", "async": true,
               "outcome": "blocked", "message": "tests fail\nmore"}),
    );
    apply(
        &mut app,
        "hook",
        json!({"event": "PreToolUse", "type": "agent", "agent": "s9", "outcome": "ok"}),
    );
    apply(
        &mut app,
        "user",
        json!({"text": "tests fail", "system": true}),
    );
    let rows = screen(&app, 100, 20);
    let at: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.contains("Stop hook lint.sh blocked: tests fail"))
        .map(|(y, _)| y)
        .collect();
    assert_eq!(at.len(), 1, "{rows:#?}");
    assert!(!rows.iter().any(|r| r.contains("more")), "{rows:#?}");
    assert!(shows(&app, 100, 20, "PreToolUse hook agent ran"));
    let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
    terminal.draw(|frame| app.render(frame)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let x = rows[at[0]].find("Stop").unwrap() as u16;
    assert_eq!(
        buffer[(x, at[0] as u16)].fg,
        crate::tui::app::palette::INK_3,
        "the hook row is muted"
    );
    assert!(shows(&app, 100, 20, "System: tests fail"), "{rows:#?}");
    assert!(!shows(&app, 100, 20, "\u{203a} tests fail"), "{rows:#?}");
    assert!(shows(&app, 100, 20, "\u{203a} run the tests"));
}

// Ultrathink, `/permissions`, `/model <id> [effort]` and presets,
// each proved by the exact body `POST /sessions/{id}/turns` would carry.

fn o1_routes() -> Vec<Value> {
    vec![json!({
        "capability": "chat",
        "candidates": [{"provider": "claude_code", "model": "claude-opus-5-5", "efforts": ["low", "medium", "high", "xhigh", "max"]}],
        "models": [
            {"provider": "claude_code", "model": "claude-opus-5-5", "alias": "opus", "efforts": ["low", "medium", "high", "xhigh", "max"]},
            {"provider": "anthropic", "model": "claude-sonnet-5-5", "alias": "sonnet", "efforts": ["low", "medium", "high"]},
            {"provider": "claude_code", "model": "claude-haiku-4-5", "alias": "haiku", "efforts": []},
        ],
    })]
}

fn o1_presets() -> Vec<Value> {
    vec![
        json!({"name": "deep", "model": "claude-opus-5-5", "effort": "max", "capability": null}),
        json!({"name": "fast", "model": "claude-sonnet-5-5", "effort": "low", "capability": "chat"}),
        json!({"name": "review", "model": "claude-opus-5-5", "effort": null, "capability": "review"}),
        json!({"name": "gone", "model": "gpt-9", "effort": null, "capability": null}),
    ]
}

fn sent_body(app: &mut App, text: &str) -> Value {
    let Some(Command::SendTurn(turn)) = submit(app, text) else {
        panic!("no turn for {text}");
    };
    crate::tui::client::outgoing_body(&turn)
}

#[test]
fn ultrathink_sends_xhigh_or_the_highest_level_below_it_and_an_explicit_effort_wins() {
    let mut app = app();
    app.set_routes(o1_routes(), "chat");
    assert_eq!(
        sent_body(&mut app, "ultrathink about the race"),
        json!({"text": "ultrathink about the race", "effort": "xhigh"})
    );
    assert_eq!(
        app.last_message.as_deref(),
        Some("ultrathink: effort xhigh for this turn")
    );
    // Quoted, it is only a word.
    assert_eq!(
        sent_body(&mut app, "what does `ultrathink` do"),
        json!({"text": "what does `ultrathink` do"})
    );
    // `/effort` for the turn wins over the keyword.
    app.pin_effort_from(&o1_routes(), "chat", "low");
    assert_eq!(
        sent_body(&mut app, "ultrathink now"),
        json!({"text": "ultrathink now", "effort": "low"})
    );
    // The pinned model's own efforts decide the level: sonnet tops at high.
    app.pin_model_from(&o1_routes(), "chat", "sonnet");
    assert_eq!(
        sent_body(&mut app, "ULTRATHINK"),
        json!({"text": "ULTRATHINK", "model": "claude-sonnet-5-5", "provider": "anthropic", "effort": "high"})
    );
    // A model that takes no effort sends none and says so.
    app.pin_model_from(&o1_routes(), "chat", "haiku");
    assert_eq!(
        sent_body(&mut app, "ultrathink"),
        json!({"text": "ultrathink", "model": "claude-haiku-4-5", "provider": "claude_code"})
    );
    assert_eq!(
        app.last_message.as_deref(),
        Some("ultrathink: claude-haiku-4-5 takes no effort setting")
    );
}

/// A route whose first candidate is an API model taking every level.
fn steer_routes() -> Vec<Value> {
    vec![json!({
        "capability": "chat",
        "candidates": [{"provider": "anthropic", "model": "claude-opus-5-5", "efforts": ["low", "medium", "high", "xhigh", "max"]}],
        "models": [
            {"provider": "anthropic", "model": "claude-opus-5-5", "efforts": ["low", "medium", "high", "xhigh", "max"]},
            {"provider": "claude_code", "model": "claude-opus-5-5", "efforts": ["low", "medium", "high", "xhigh", "max"]},
            {"provider": "claude_code", "model": "claude-haiku-4-5", "efforts": []},
        ],
    })]
}

/// The planned `route` item a turn logs at its start.
fn planned(app: &mut App, provider: &str, model: &str, effort: Option<&str>) {
    apply(
        app,
        "route",
        json!({"provider": provider, "model": model, "effort": effort, "planned": true}),
    );
}

#[test]
fn ultrathink_typed_into_a_running_turn_asks_and_the_raised_route_item_says_it_runs() {
    let mut app = app();
    app.set_routes(steer_routes(), "chat");
    apply(&mut app, "user", json!({"text": "fix the tests"}));
    planned(&mut app, "anthropic", "claude-opus-5-5", Some("low"));
    let Some(Command::Steer(text, effort)) = submit(&mut app, "ultrathink harder") else {
        panic!("no steer");
    };
    assert_eq!(
        (text.as_str(), effort.as_deref()),
        ("ultrathink harder", Some("xhigh"))
    );
    assert_eq!(
        crate::tui::client::steer_body(&text, effort.as_deref()),
        json!({"text": "ultrathink harder", "effort": "xhigh"})
    );
    // Typing it asks nothing yet; the 202 only means asked, and the turn
    // still runs at low.
    assert_eq!(app.last_message, None);
    app.steer_accepted(effort.as_deref());
    assert_eq!(
        app.last_message.as_deref(),
        Some("ultrathink: asked for xhigh")
    );
    let Some(Command::Steer(_, again)) = submit(&mut app, "ultrathink again") else {
        panic!("no steer");
    };
    assert_eq!(again.as_deref(), Some("xhigh"), "nothing ran raised yet");
    // The loop took it: its own route item says the rest of the turn runs at it.
    apply(
        &mut app,
        "route",
        json!({"provider": "anthropic", "model": "claude-opus-5-5", "effort": "xhigh", "raised": true}),
    );
    assert_eq!(
        app.last_message.as_deref(),
        Some("ultrathink: the rest of this turn runs at xhigh")
    );
    assert_eq!(
        submit(&mut app, "ultrathink once more"),
        Some(Command::Steer("ultrathink once more".into(), None))
    );
    assert_eq!(
        app.last_message.as_deref(),
        Some("ultrathink: effort stays xhigh, at or above xhigh")
    );
    // No keyword, no effort: the body is the steer as it was.
    assert_eq!(
        crate::tui::client::steer_body("also the docs", None),
        json!({"text": "also the docs"})
    );
}

#[test]
fn a_refused_steer_never_says_asked_and_a_later_raised_item_says_nothing_of_it() {
    let mut app = app();
    app.set_routes(steer_routes(), "chat");
    apply(&mut app, "user", json!({"text": "fix the tests"}));
    planned(&mut app, "anthropic", "claude-opus-5-5", Some("low"));
    let Some(Command::Steer(text, effort)) = submit(&mut app, "ultrathink") else {
        panic!("no steer");
    };
    assert_eq!(effort.as_deref(), Some("xhigh"));
    assert_eq!(app.last_message, None, "nothing was asked yet");
    // The server refused it (a 409): it asked for nothing.
    app.steer_refused(&text);
    assert!(
        !app.last_message
            .as_deref()
            .is_some_and(|m| m.contains("asked for"))
    );
    apply(
        &mut app,
        "route",
        json!({"provider": "anthropic", "model": "claude-opus-5-5", "effort": "xhigh", "raised": true}),
    );
    assert_ne!(
        app.last_message.as_deref(),
        Some("ultrathink: the rest of this turn runs at xhigh")
    );
}

#[test]
fn a_turn_another_client_started_is_judged_by_its_own_route_item_and_not_before_it_arrives() {
    let mut app = app();
    app.set_routes(steer_routes(), "chat");
    apply(&mut app, "user", json!({"text": "started on the desktop"}));
    // No route item of this turn yet: no effort is sent, and it says why.
    assert_eq!(
        submit(&mut app, "ultrathink"),
        Some(Command::Steer("ultrathink".into(), None))
    );
    assert_eq!(
        app.last_message.as_deref(),
        Some("ultrathink: this turn's effort is not known yet, so no effort is sent")
    );
    planned(&mut app, "anthropic", "claude-opus-5-5", Some("max"));
    assert_eq!(
        submit(&mut app, "ultrathink"),
        Some(Command::Steer("ultrathink".into(), None))
    );
    assert_eq!(
        app.last_message.as_deref(),
        Some("ultrathink: effort stays max, at or above xhigh")
    );
    // The next turn does not inherit it: until its own planned item arrives
    // the effort is unknown again.
    apply(&mut app, "turn.done", json!({}));
    apply(&mut app, "user", json!({"text": "next"}));
    assert_eq!(
        submit(&mut app, "ultrathink"),
        Some(Command::Steer("ultrathink".into(), None))
    );
    assert_eq!(
        app.last_message.as_deref(),
        Some("ultrathink: this turn's effort is not known yet, so no effort is sent")
    );
    planned(&mut app, "anthropic", "claude-opus-5-5", Some("low"));
    let Some(Command::Steer(_, effort)) = submit(&mut app, "ultrathink") else {
        panic!("no steer");
    };
    assert_eq!(effort.as_deref(), Some("xhigh"));
}

#[test]
fn a_steer_into_a_cli_turn_says_the_next_turn_takes_the_level() {
    let mut cli = app();
    cli.set_routes(steer_routes(), "chat");
    apply(&mut cli, "user", json!({"text": "fix the tests"}));
    planned(&mut cli, "claude_code", "claude-opus-5-5", Some("low"));
    let Some(Command::Steer(_, effort)) = submit(&mut cli, "ultrathink") else {
        panic!("no steer");
    };
    assert_eq!(effort.as_deref(), Some("xhigh"));
    assert_eq!(
        cli.last_message.as_deref(),
        Some("ultrathink: claude_code keeps its effort for this turn; the next turn runs at xhigh")
    );
    // Accepted, the CLI turn still runs at low: the word raises again.
    cli.steer_accepted(effort.as_deref());
    let Some(Command::Steer(_, again)) = submit(&mut cli, "ultrathink again") else {
        panic!("no steer");
    };
    assert_eq!(again.as_deref(), Some("xhigh"));
}

#[test]
fn ultrathink_in_a_steer_never_lowers_a_turn_at_max_or_a_model_with_no_effort() {
    let mut app = app();
    app.set_routes(steer_routes(), "chat");
    apply(&mut app, "user", json!({"text": "refactor it"}));
    planned(&mut app, "anthropic", "claude-opus-5-5", Some("max"));
    assert_eq!(
        submit(&mut app, "ultrathink"),
        Some(Command::Steer("ultrathink".into(), None))
    );
    assert_eq!(
        app.last_message.as_deref(),
        Some("ultrathink: effort stays max, at or above xhigh")
    );
    apply(&mut app, "turn.done", json!({}));
    apply(&mut app, "user", json!({"text": "go"}));
    planned(&mut app, "claude_code", "claude-haiku-4-5", None);
    assert_eq!(
        submit(&mut app, "ultrathink"),
        Some(Command::Steer("ultrathink".into(), None))
    );
    assert_eq!(
        app.last_message.as_deref(),
        Some("ultrathink: claude-haiku-4-5 takes no effort setting")
    );
}

#[test]
fn permissions_sets_the_mode_of_every_later_turn_and_an_unknown_mode_posts_nothing() {
    let mut app = app();
    assert_eq!(submit(&mut app, "/permissions nonsense"), None);
    assert_eq!(
        app.last_message.as_deref(),
        Some(
            "/permissions <mode>: default, plan, acceptEdits, dontAsk, bypassPermissions, auto or ask"
        )
    );
    assert_eq!(sent_body(&mut app, "hi"), json!({"text": "hi"}));
    assert_eq!(submit(&mut app, "/permissions dontAsk"), None);
    assert_eq!(
        sent_body(&mut app, "one"),
        json!({"text": "one", "mode": "dontAsk"})
    );
    assert_eq!(
        sent_body(&mut app, "two"),
        json!({"text": "two", "mode": "dontAsk"})
    );
    // `ask` is the server's `default`.
    submit(&mut app, "/permissions ask");
    assert_eq!(
        sent_body(&mut app, "three"),
        json!({"text": "three", "mode": "default"})
    );
    assert!(
        crate::tui::slash::COMMANDS
            .iter()
            .any(|(n, _)| *n == "permissions")
    );
}

#[test]
fn model_with_an_effort_holds_for_the_session_and_the_footer_names_model_effort_and_mode() {
    let mut app = app();
    app.set_routes(o1_routes(), "chat");
    assert_eq!(
        submit(&mut app, "/model sonnet high"),
        Some(Command::PinModel("sonnet high".into()))
    );
    app.pin_model_from(&o1_routes(), "chat", "sonnet high");
    assert_eq!(
        app.last_message.as_deref(),
        Some("Model claude-sonnet-5-5 at effort high for this session")
    );
    submit(&mut app, "/permissions plan");
    assert!(shows(
        &app,
        120,
        20,
        "next turn: claude-sonnet-5-5 high plan"
    ));
    let pinned = json!({"text": "a", "mode": "plan", "model": "claude-sonnet-5-5", "provider": "anthropic", "effort": "high"});
    assert_eq!(sent_body(&mut app, "a"), pinned);
    let mut again = pinned.clone();
    again["text"] = json!("b");
    assert_eq!(sent_body(&mut app, "b"), again, "held for the session");
    // A one turn `/effort` wins for that turn alone.
    app.pin_effort_from(&o1_routes(), "chat", "low");
    assert_eq!(sent_body(&mut app, "c")["effort"], "low");
    assert_eq!(sent_body(&mut app, "d")["effort"], "high");
    // An effort the model does not take changes nothing and lists them.
    app.pin_model_from(&o1_routes(), "chat", "haiku high");
    assert_eq!(
        app.last_message.as_deref(),
        Some("claude-haiku-4-5 takes no effort setting")
    );
    app.pin_model_from(&o1_routes(), "chat", "opus ultra");
    assert_eq!(
        app.last_message.as_deref(),
        Some("Unknown effort ultra; claude-opus-5-5 takes: low, medium, high, xhigh, max")
    );
    assert_eq!(sent_body(&mut app, "e")["model"], "claude-sonnet-5-5");
    // A bare `/model <id>` drops the session's effort.
    app.pin_model_from(&o1_routes(), "chat", "opus");
    assert_eq!(
        sent_body(&mut app, "f"),
        json!({"text": "f", "mode": "plan", "model": "claude-opus-5-5", "provider": "claude_code"})
    );
}

#[test]
fn a_preset_picked_from_the_list_rides_on_every_turn_and_an_explicit_effort_still_wins() {
    let mut app = app();
    app.set_routes(o1_routes(), "chat");
    assert_eq!(submit(&mut app, "/preset"), Some(Command::ListPresets));
    app.open_presets(&o1_presets());
    // The `review` preset is another capability's, so the list has two.
    assert!(shows(&app, 120, 20, "deep"));
    assert!(shows(&app, 120, 20, "claude-sonnet-5-5 low"));
    assert!(!shows(&app, 120, 20, "review"));
    // Nor a preset whose model the route does not offer, as the desktop.
    assert!(!shows(&app, 120, 20, "gone"));
    app.on_key(key(KeyCode::Char('2')));
    assert_eq!(
        app.last_message.as_deref(),
        Some("Preset fast: claude-sonnet-5-5 low for this session")
    );
    assert!(shows(
        &app,
        120,
        20,
        "next turn: claude-sonnet-5-5 low (preset fast)"
    ));
    assert_eq!(
        sent_body(&mut app, "go"),
        json!({"text": "go", "preset": "fast"})
    );
    assert_eq!(
        sent_body(&mut app, "on"),
        json!({"text": "on", "preset": "fast"})
    );
    // The keyword reads the preset model's efforts; the server lets an
    // explicit effort win over the preset's.
    assert_eq!(
        sent_body(&mut app, "ultrathink"),
        json!({"text": "ultrathink", "preset": "fast", "effort": "high"})
    );
    // `/model` replaces the preset; `/preset <name>` and `/preset off`.
    app.pin_model_from(&o1_routes(), "chat", "opus");
    assert_eq!(
        sent_body(&mut app, "m"),
        json!({"text": "m", "model": "claude-opus-5-5", "provider": "claude_code"})
    );
    assert_eq!(
        submit(&mut app, "/preset deep"),
        Some(Command::PickPreset("deep".into()))
    );
    app.preset_from(&o1_presets(), "deep");
    assert_eq!(
        sent_body(&mut app, "n"),
        json!({"text": "n", "preset": "deep"})
    );
    app.preset_from(&o1_presets(), "nope");
    assert_eq!(
        app.last_message.as_deref(),
        Some("Unknown preset nope; this session can pick: deep, fast")
    );
    assert_eq!(submit(&mut app, "/preset off"), None);
    assert_eq!(app.last_message.as_deref(), Some("Preset off"));
    assert_eq!(sent_body(&mut app, "o"), json!({"text": "o"}));
}

/// `ultrathink` raises a turn, never lowers it. A
/// session effort, a preset's or the candidate's configured one at or
/// above the keyword's level stays, and the message says so.
#[test]
fn ultrathink_never_lowers_a_session_preset_or_configured_effort() {
    let mut app = app();
    app.set_routes(o1_routes(), "chat");
    app.pin_model_from(&o1_routes(), "chat", "opus max");
    assert_eq!(
        sent_body(&mut app, "ultrathink"),
        json!({"text": "ultrathink", "model": "claude-opus-5-5", "provider": "claude_code", "effort": "max"})
    );
    assert_eq!(
        app.last_message.as_deref(),
        Some("ultrathink: effort stays max, at or above xhigh")
    );
    // The `deep` preset runs at max: the keyword sends no xhigh under it.
    app.preset_from(&o1_presets(), "deep");
    assert_eq!(
        sent_body(&mut app, "ultrathink"),
        json!({"text": "ultrathink", "preset": "deep"})
    );
    // A candidate configured at max keeps it too.
    let mut table = o1_routes();
    table[0]["candidates"][0]["effort"] = json!("max");
    let mut app = self::app();
    app.set_routes(table, "chat");
    assert_eq!(
        sent_body(&mut app, "ultrathink"),
        json!({"text": "ultrathink"})
    );
    // Below the keyword's level it raises the turn alone.
    let mut app = self::app();
    app.set_routes(o1_routes(), "chat");
    app.pin_model_from(&o1_routes(), "chat", "opus low");
    assert_eq!(sent_body(&mut app, "ultrathink")["effort"], "xhigh");
    assert_eq!(sent_body(&mut app, "next")["effort"], "low");
}

/// A one turn `/effort` that overrides the keyword says
/// so; a third `/model` argument is refused; with no routes loaded the
/// keyword says that, not that the model takes no effort.
#[test]
fn ultrathink_says_why_it_sends_nothing_and_model_takes_two_arguments_at_most() {
    let mut app = app();
    app.set_routes(o1_routes(), "chat");
    app.pin_effort_from(&o1_routes(), "chat", "low");
    assert_eq!(sent_body(&mut app, "ultrathink")["effort"], "low");
    assert_eq!(
        app.last_message.as_deref(),
        Some("ultrathink: /effort low wins for this turn")
    );
    app.pin_model_from(&o1_routes(), "chat", "sonnet high extra");
    assert_eq!(
        app.last_message.as_deref(),
        Some("/model <name> [effort]: one model and at most one effort")
    );
    assert!(app.pin_model.is_none());
    let mut bare = self::app();
    assert_eq!(
        sent_body(&mut bare, "ultrathink"),
        json!({"text": "ultrathink"})
    );
    assert_eq!(
        bare.last_message.as_deref(),
        Some("ultrathink: no routes are loaded yet, so no effort is sent")
    );
}

/// `/effort` is checked against the preset's model when
/// a preset is picked, never the route's first candidate.
#[test]
fn effort_is_checked_against_the_presets_model() {
    let mut app = app();
    app.set_routes(o1_routes(), "chat");
    app.preset_from(&o1_presets(), "fast");
    // The first candidate takes max; the preset's sonnet does not.
    app.pin_effort_from(&o1_routes(), "chat", "max");
    assert_eq!(
        app.last_message.as_deref(),
        Some("Unknown effort max; claude-sonnet-5-5 takes: low, medium, high")
    );
    assert!(app.pin_effort.is_none());
    // A first candidate taking none does not refuse what sonnet takes.
    let mut table = o1_routes();
    table[0]["candidates"][0]["efforts"] = json!([]);
    app.pin_effort_from(&table, "chat", "medium");
    assert_eq!(app.pin_effort.as_deref(), Some("medium"));
    assert_eq!(
        sent_body(&mut app, "go"),
        json!({"text": "go", "preset": "fast", "effort": "medium"})
    );
}

/// A preset whose model the route no longer offers
/// checks `/effort` against the route's first candidate, never against
/// nothing.
#[test]
fn effort_falls_back_to_the_first_candidate_when_the_presets_model_is_gone() {
    let mut app = app();
    app.set_routes(o1_routes(), "chat");
    app.preset_from(&o1_presets(), "fast");
    let mut table = o1_routes();
    table[0]["models"] = json!([]);
    app.pin_effort_from(&table, "chat", "max");
    assert_eq!(app.pin_effort.as_deref(), Some("max"));
    assert_eq!(
        app.last_message.as_deref(),
        Some("Effort max for the next turn")
    );
}

// A send on an idle plan session the row marks asks
// first; resume anyway sends here, start fresh sends in a new session of the
// same folder and route, and the choice covers that one send.
fn stale_row(app: &mut App) {
    app.on_rows(
        &[json!({"id": "s1", "state": "idle", "capability": "deep", "cwd": "/w", "resume_warn_at": 1})],
        true,
    );
}

#[test]
fn a_stale_plan_session_holds_the_message_behind_a_card_and_each_answer_covers_one_send() {
    let mut app = app();
    stale_row(&mut app);
    assert_eq!(submit(&mut app, "go on"), None);
    let text = screen(&app, 100, 30).join("\n");
    assert!(text.contains("Resume this idle conversation?"), "{text}");
    // Resume anyway sends here.
    let sent = app.on_key(key(KeyCode::Char('a')));
    assert_eq!(
        sent,
        Some(Command::SendTurn(Outgoing::plain("go on", None)))
    );
    // The next send asks again: nothing was remembered.
    assert_eq!(submit(&mut app, "and more"), None);
    // Enter starts fresh, it never spends the limit.
    let Some(Command::StartFresh { fresh, turn }) = app.on_key(key(KeyCode::Enter)) else {
        panic!("no fresh start");
    };
    assert_eq!(fresh, json!({"capability": "deep", "cwd": "/w"}));
    assert_eq!(turn.text, "and more");
    // `s` starts fresh too.
    assert_eq!(submit(&mut app, "again"), None);
    assert!(matches!(
        app.on_key(key(KeyCode::Char('s'))),
        Some(Command::StartFresh { .. })
    ));
    // Esc keeps the message to edit.
    assert_eq!(submit(&mut app, "third"), None);
    assert_eq!(app.on_key(key(KeyCode::Esc)), None);
    assert_eq!(app.input.text(), "third");
    // A row with no warning sends at once.
    app.on_rows(
        &[json!({"id": "s1", "state": "idle", "resume_warn_at": null})],
        false,
    );
    assert!(matches!(
        submit(&mut app, "now"),
        Some(Command::SendTurn(_))
    ));
}

/// `/sessions <repo>` and `/compact idle [on|off]` are
/// the terminal's forms of the desktop's repository filter and its idle
/// compaction switch (`sidebar.js`'s `repoMatches`, Settings > Providers'
/// switch), and the filter and the doctor's sweep line read the shared
/// fixtures the desktop's `dev/diff_test.mjs` runs.
#[test]
fn the_repo_filter_and_the_idle_switch_have_terminal_forms() {
    let mut app = app();
    assert_eq!(
        submit(&mut app, "/sessions alpha"),
        Some(Command::ListSessionsIn("alpha".into()))
    );
    assert_eq!(submit(&mut app, "/sessions"), Some(Command::ListSessions));
    assert_eq!(
        submit(&mut app, "/sessions archived"),
        Some(Command::ListArchived)
    );
    assert_eq!(
        submit(&mut app, "/compact idle"),
        Some(Command::CompactIdle(None))
    );
    assert_eq!(
        submit(&mut app, "/compact idle off"),
        Some(Command::CompactIdle(Some(false)))
    );
    assert_eq!(
        submit(&mut app, "/compact idle on"),
        Some(Command::CompactIdle(Some(true)))
    );
    assert_eq!(submit(&mut app, "/compact"), Some(Command::Compact));
    assert_eq!(submit(&mut app, "/compact idle maybe"), None);
    assert_eq!(app.last_message.as_deref(), Some("/compact idle [on|off]"));
}

/// A server that answers `GET /sessions` with
/// one row `s1` and `GET /doctor` with a sweep record and the idle switch
/// on, and anything else 404, one connection at a time.
fn status_server() -> u16 {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            reader.read_line(&mut first).unwrap_or(0);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let path = first.split_whitespace().nth(1).unwrap_or_default();
            let (status, body) = match path {
                "/sessions" => (
                    200,
                    json!([{"id": "s1", "capability": "chat", "model": "m", "cost_usd": 0.0}]),
                ),
                "/doctor" => (
                    200,
                    json!({"compact": {"idle": true}, "retention": {
                        "at": 1_793_889_000_u64, "deleted": 3,
                        "bytes": 1_572_864, "kept": ["a", "b"],
                    }}),
                ),
                _ => (404, json!({})),
            };
            let body = body.to_string();
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        }
    });
    port
}

/// `/status` and `/compact idle`, typed and
/// dispatched through `handle` as the event loop does, ask the server on a
/// thread of their own, and the line that thread sends reaches the status
/// line when the loop drains its channel, drawn on the screen.
#[test]
fn the_status_and_idle_switch_threads_reach_the_status_line() {
    let client = crate::tui::client::Client::new(&crate::tui::client::ServeInfo {
        port: status_server(),
        token: "t".into(),
        pid: 0,
    });
    let quiet = || std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mut ctx = super::Loop {
        home: std::env::temp_dir(),
        client,
        session_id: "s1".into(),
        feed: super::Feed {
            rx: std::sync::mpsc::channel().1,
            side: std::sync::mpsc::channel().1,
            alive: quiet(),
        },
        fire: super::FireFeed {
            rx: std::sync::mpsc::channel().1,
            alive: quiet(),
        },
        children: Default::default(),
        shells: Default::default(),
        shell_cancel: None,
        shell_done: std::sync::mpsc::channel(),
        sent: std::sync::mpsc::channel(),
        lines: std::sync::mpsc::channel(),
        osc777: false,
    };
    let mut dictation =
        super::dictation::DictationController::from_config(&crate::config::Config::default());
    let mut app = app();
    // Typed, dispatched, then drained as the event loop does each tick.
    let mut ask = |app: &mut App, line: &str| {
        let command = submit(app, line).expect("no command");
        app.last_message = None;
        super::handle(app, &mut ctx, &mut dictation, command);
        let start = std::time::Instant::now();
        while app.last_message.is_none() {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(10),
                "the thread sent no line"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
            super::take_lines(app, &ctx.lines.1);
        }
    };
    ask(&mut app, "/status");
    let status = app.last_message.clone().unwrap();
    assert!(
        status.ends_with(
            "Last run folder sweep: 3 folders, 1.5 MB freed, 2 worktrees kept, 2026-11-05 14:30 UTC"
        ),
        "{status}"
    );
    ask(&mut app, "/compact idle");
    assert_eq!(
        app.last_message.as_deref(),
        Some("Idle compaction on; /compact idle on or /compact idle off")
    );
    assert!(shows(&app, 120, 20, "Idle compaction on"));
}

/// The ten slots as the server's routes keep them, for
/// the terminal's calls in these tests (`tests/slots.rs` drives the real
/// routes).
fn slot_route(slots: &mut [Value], ask: &crate::tui::app::SlotAsk) -> (u16, Value) {
    use crate::tui::app::SlotAsk;
    match ask {
        SlotAsk::List | SlotAsk::Get(_) => {}
        SlotAsk::Set(n, text) => {
            slots[*n as usize - 1] = json!({"n": n, "text": text, "name": null})
        }
        SlotAsk::Clear(n) => slots[*n as usize - 1] = json!({"n": n, "text": "", "name": null}),
    }
    (200, json!({ "slots": slots }))
}

fn slot_call(app: &mut App, slots: &mut [Value], line: &str) {
    let Some(Command::Slot(ask)) = submit(app, line) else {
        panic!("{line} is no slot call");
    };
    let answer = slot_route(slots, &ask);
    app.slot_answer(&ask, Ok(answer));
}

/// `/slot 3 set hello` then `/slot 3` puts `hello` in
/// the composer, never sent; `/slot` lists the ten and a digit picks one;
/// a refusal says the server's words.
#[test]
fn slot_3_set_hello_then_slot_3_puts_hello_in_the_composer() {
    let mut app = app();
    let mut slots: Vec<Value> = (1..=10)
        .map(|n| json!({"n": n, "text": "", "name": null}))
        .collect();
    slot_call(&mut app, &mut slots, "/slot 3 set hello");
    assert_eq!(app.last_message.as_deref(), Some("Slot 3 saved"));
    assert_eq!(app.input.text(), "");
    slot_call(&mut app, &mut slots, "/slot 3");
    assert_eq!(app.input.text(), "hello");
    assert_eq!(
        app.last_message.as_deref(),
        Some("Slot 3 is in the composer")
    );
    assert!(shows(&app, 100, 20, "hello"));
    app.input.clear();

    slot_call(&mut app, &mut slots, "/slot 5");
    assert_eq!(
        app.last_message.as_deref(),
        Some("Slot 5 is empty; /slot 5 set <text> stores one")
    );
    assert_eq!(app.input.text(), "");

    slot_call(&mut app, &mut slots, "/slot");
    assert!(shows(&app, 100, 24, "3  hello"));
    assert!(shows(&app, 100, 24, "1  <empty>"));
    app.on_key(key(KeyCode::Char('3')));
    assert!(app.slot_popup.is_none());
    assert_eq!(app.input.text(), "hello");
    app.input.clear();

    // Slot ten by Up from the first row, then Enter.
    slot_call(&mut app, &mut slots, "/slot 10 set /compact");
    slot_call(&mut app, &mut slots, "/slot");
    app.on_key(key(KeyCode::Up));
    app.on_key(key(KeyCode::Enter));
    assert_eq!(app.input.text(), "/compact");
    app.input.clear();

    slot_call(&mut app, &mut slots, "/slot 3 clear");
    assert_eq!(app.last_message.as_deref(), Some("Slot 3 cleared"));
    assert_eq!(slots[2]["text"], "");

    assert_eq!(submit(&mut app, "/slot 3 set"), None);
    assert_eq!(
        app.last_message.as_deref(),
        Some("/slot [n] [set <text>|clear], n from 1 to 10")
    );
    let ask = crate::tui::app::SlotAsk::Set(1, " ".into());
    app.slot_answer(&ask, Ok((400, json!({"error": "a slot's text is empty"}))));
    assert_eq!(
        app.last_message.as_deref(),
        Some("slot: a slot's text is empty")
    );
}

/// `/slot`'s arguments parse as the shared cases say,
/// the cases the desktop's `parseSlot` runs in `dev/diff_test.mjs`.
#[test]
fn every_shared_slot_case_parses_as_the_fixture_says() {
    use crate::tui::app::{SlotAsk, parse_slot};
    let cases: Vec<Value> = serde_json::from_str(include_str!("slot_cases.json")).unwrap();
    assert!(cases.len() >= 10);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let got = parse_slot(case["args"].as_str().unwrap());
        let n = case["ask"]["n"].as_u64().unwrap_or_default();
        let want = match case["ask"]["verb"].as_str() {
            Some("list") => Ok(SlotAsk::List),
            Some("get") => Ok(SlotAsk::Get(n)),
            Some("set") => Ok(SlotAsk::Set(
                n,
                case["ask"]["text"].as_str().unwrap().to_string(),
            )),
            Some("clear") => Ok(SlotAsk::Clear(n)),
            _ => Err(case["error"].as_str().unwrap()),
        };
        assert_eq!(got, want, "{name}");
    }
}

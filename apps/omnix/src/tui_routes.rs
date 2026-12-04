//! The routes only the terminal client needs (`docs/omnix.md` 4.10's
//! "Terminal client"). `serve.rs` dispatches here; every
//! other route the client calls is one the desktop already uses.
//!
//! `POST /sessions/{id}/shell` logs a `!` line's command card. The client
//! ran the command itself in the session's own pty (`POST
//! /sessions/{id}/terminals`), so the server runs nothing here: it checks
//! the body, caps the output and records one `shell` item through
//! `turn::record`, the one writer of every log item, so the card replays
//! from the log like everything else the transcript draws.

use std::path::Path;

use serde_json::{Value, json};

use crate::session::Sessions;

/// How much of a `!` line's output the item keeps: the own tools' output
/// cap, its first and last half kept around one marker line.
pub(crate) const SHELL_OUTPUT_CAP: usize = 16 * 1024;

/// `POST /sessions/{id}/shell`: the status and the JSON body to answer
/// (none for the 204 and the 404).
pub(crate) fn shell(
    home: &Path,
    sessions: &Sessions,
    id: &str,
    body: &[u8],
) -> (u16, Option<Value>) {
    let dir = home.join("runs").join(id);
    if sessions.is_deleted(id) || !dir.join(omnix::log::FILE_NAME).is_file() {
        return (404, None);
    }
    let bad = |e: &str| (400, Some(json!({"error": e})));
    let Ok(body) = serde_json::from_slice::<Value>(body) else {
        return bad("bad json");
    };
    if !body.is_object() {
        return bad("the body must be a JSON object");
    }
    let Some(command) = body["command"].as_str().filter(|c| !c.trim().is_empty()) else {
        return bad("command is required");
    };
    let Some(output) = body["output"].as_str() else {
        return bad("output must be a string");
    };
    let exit_code = match &body["exit_code"] {
        Value::Null => Value::Null,
        Value::Number(n) if n.is_i64() => json!(n.as_i64()),
        _ => return bad("exit_code must be an integer or null"),
    };
    let interrupted = match &body["interrupted"] {
        Value::Null => false,
        Value::Bool(b) => *b,
        _ => return bad("interrupted must be a boolean"),
    };
    let mut item = json!({
        "command": command,
        "output": cap_output(output, SHELL_OUTPUT_CAP),
        "exit_code": exit_code,
    });
    if interrupted {
        item["interrupted"] = json!(true);
    }
    // The first touch of a session after a restart repairs its log, as
    // every other route that writes or reads one does.
    sessions.reopen(id);
    crate::turn::record(&dir, sessions, id, "shell", item);
    (204, None)
}

/// `text` whole when it fits `cap` bytes, else its head and tail around
/// the output cap's own banner: the library's `truncate_middle`, which
/// every tool result already goes through (one cap, one
/// banner).
pub(crate) fn cap_output(text: &str, cap: usize) -> String {
    omnix::truncate::truncate_middle(text, omnix::truncate::Policy::Bytes(cap))
}

/// The command and output a `!` card carries, cut so the request body
/// fits the server's 64 KiB cap whatever the text (a 16 KiB
/// output of control characters triples in JSON, and a 413 would lose a
/// card whose command already ran): the output to `SHELL_OUTPUT_CAP` and
/// the command to 8 KiB first, then both halved until the body fits.
pub(crate) fn fit_card(command: &str, output: &str) -> (String, String) {
    let (mut command_cap, mut output_cap) = (8 * 1024, SHELL_OUTPUT_CAP);
    loop {
        let (c, o) = (
            cap_output(command, command_cap),
            cap_output(output, output_cap),
        );
        let body = json!({"command": c, "output": o, "exit_code": 0, "interrupted": false});
        let fits = serde_json::to_vec(&body).map_or(0, |b| b.len()) <= BODY_ROOM;
        if fits || output_cap < 256 {
            return (c, o);
        }
        command_cap /= 2;
        output_cap /= 2;
    }
}

/// What a card's body may take of the server's 64 KiB cap, room left for
/// the request line and headers.
const BODY_ROOM: usize = 60 * 1024;

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> (tempfile::TempDir, Sessions, String) {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let id = sessions
            .create_session("chat", Some("/w"), &[], None, "session", None, None)
            .unwrap();
        (home, sessions, id)
    }

    fn items(home: &Path, id: &str) -> Vec<Value> {
        omnix::log::read(&home.join("runs").join(id)).unwrap()
    }

    #[test]
    fn a_shell_line_is_logged_as_one_shell_item_and_answers_204() {
        let (home, sessions, id) = session();
        let body = br#"{"command":"cargo --version","output":"cargo 1.90.0\n","exit_code":0}"#;
        assert_eq!(shell(home.path(), &sessions, &id, body), (204, None));
        let logged = items(home.path(), &id);
        let last = logged.last().unwrap();
        assert_eq!(last["item"], "shell");
        assert_eq!(
            last["data"],
            json!({"command": "cargo --version", "output": "cargo 1.90.0\n", "exit_code": 0})
        );
        assert!(last["seq"].as_u64().is_some());

        let stopped = br#"{"command":"sleep 9","output":"","exit_code":null,"interrupted":true}"#;
        assert_eq!(shell(home.path(), &sessions, &id, stopped), (204, None));
        let last = items(home.path(), &id).pop().unwrap();
        assert_eq!(last["data"]["interrupted"], true);
        assert!(last["data"]["exit_code"].is_null());
    }

    #[test]
    fn a_bad_body_is_a_400_naming_the_field_and_an_unknown_session_a_404() {
        let (home, sessions, id) = session();
        for (body, error) in [
            (&b"nope"[..], "bad json"),
            (b"[]", "the body must be a JSON object"),
            (br#"{"output":""}"#, "command is required"),
            (br#"{"command":"  ","output":""}"#, "command is required"),
            (br#"{"command":"ls","output":3}"#, "output must be a string"),
            (
                br#"{"command":"ls","output":"","exit_code":"1"}"#,
                "exit_code must be an integer or null",
            ),
            (
                br#"{"command":"ls","output":"","exit_code":1.5}"#,
                "exit_code must be an integer or null",
            ),
            (
                br#"{"command":"ls","output":"","interrupted":"yes"}"#,
                "interrupted must be a boolean",
            ),
        ] {
            assert_eq!(
                shell(home.path(), &sessions, &id, body),
                (400, Some(json!({"error": error}))),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
        let before = items(home.path(), &id).len();
        assert_eq!(
            shell(
                home.path(),
                &sessions,
                "0123abcd",
                br#"{"command":"ls","output":""}"#
            ),
            (404, None)
        );
        assert_eq!(items(home.path(), &id).len(), before, "nothing logged");
    }

    #[test]
    fn a_long_output_keeps_its_head_and_tail_around_a_marker() {
        let text: String = (0..3000).map(|n| format!("line {n}\n")).collect();
        let cut = cap_output(&text, SHELL_OUTPUT_CAP);
        assert!(cut.len() < text.len() && cut.len() <= SHELL_OUTPUT_CAP + 200);
        assert!(cut.starts_with("line 0\n"));
        assert!(cut.trim_end().ends_with("line 2999"));
        assert!(
            cut.contains("Warning: truncated output"),
            "the cap's own banner"
        );
        assert_eq!(cap_output("short", SHELL_OUTPUT_CAP), "short");
    }

    /// An output of control characters (each six bytes in
    /// JSON) and a long command still post under the 64 KiB cap.
    #[test]
    fn a_card_always_fits_the_bodys_cap() {
        let output: String = (0..20_000)
            .map(|i| if i % 50 == 49 { '\n' } else { '\u{1}' })
            .collect();
        let command = "x".repeat(70_000);
        let (c, o) = fit_card(&command, &output);
        let body = json!({"command": c, "output": o, "exit_code": 0, "interrupted": false});
        assert!(serde_json::to_vec(&body).unwrap().len() <= BODY_ROOM);
        assert!(o.contains("Warning: truncated output"));
        assert_eq!(fit_card("ls", "a\n"), ("ls".to_string(), "a\n".to_string()));
    }

    /// A `shell` item after a failed turn leaves the row reading `error`,
    /// and the model never sees one (`rebuild_messages` skips it).
    #[test]
    fn a_shell_item_changes_no_row_state_and_reaches_no_model() {
        let items = vec![
            json!({"v": 1, "capability": "chat"}),
            json!({"item": "user", "data": {"text": "go"}}),
            json!({"item": "turn.done", "data": {"stop": {"type": "other", "reason": "error"}}}),
            json!({"item": "shell", "data": {"command": "ls", "output": "a\n", "exit_code": 0}}),
        ];
        let fold = crate::rowcache::Fold::of(&items);
        assert_eq!(fold.state(false, false), "error");
        let messages = crate::turn::rebuild_messages(&items);
        assert_eq!(messages.len(), 1, "only the user message");
    }
}

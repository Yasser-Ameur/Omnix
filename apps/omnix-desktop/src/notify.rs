//! Which server events raise a native notification (4.12): a session parking on a decision, a top level turn
//! ending, a child agent finishing, and a routine running, each behind its
//! own toggle in `desktop.json`, and only while the window is not focused.
//! The first three are read off the `GET /events` firehose's rows, so they
//! come from every session, not only the one on screen; a routine is the
//! Omnix Bots plugin's `bots.routine` log item, which only a session's own
//! stream carries. Pure functions, so the rule tests with no window.

use serde_json::{Value, json};

use crate::desk::Notifications;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Park,
    TurnEnd,
    ChildDone,
    Routine,
}

/// What one `session.changed` row means against the row seen before it:
/// a park when it starts awaiting, a turn end (a child's done for a row
/// with a `parent`) when it stops running without parking. A row seen for
/// the first time means nothing, so a connect's snapshot raises none.
pub fn from_rows(before: Option<&Value>, row: &Value) -> Option<Kind> {
    let before = before?;
    let on = |r: &Value, key: &str| r[key] == true;
    if on(row, "awaiting") && !on(before, "awaiting") {
        return Some(Kind::Park);
    }
    if on(before, "running") && !on(row, "running") && !on(row, "awaiting") {
        return Some(if row["parent"].is_string() {
            Kind::ChildDone
        } else {
            Kind::TurnEnd
        });
    }
    None
}

/// Whether `kind` notifies: the window is unfocused and its toggle is on.
pub fn should_notify(kind: Kind, window_focused: bool, on: &Notifications) -> bool {
    !window_focused
        && match kind {
            Kind::Park => on.park,
            Kind::TurnEnd => on.turn_end,
            Kind::ChildDone => on.child_done,
            Kind::Routine => on.routine,
        }
}

/// A row's name in a notification: its title, else its capability, else
/// its id.
fn label(row: &Value) -> String {
    ["title", "capability", "id"]
        .iter()
        .find_map(|k| row[*k].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("A session")
        .to_string()
}

/// The title and body for a row's park, turn end or child done.
pub fn row_text(kind: Kind, row: &Value) -> (String, String) {
    let name = label(row);
    match kind {
        Kind::Park => (
            "Omnix needs a decision".into(),
            format!("{name} is waiting on you"),
        ),
        Kind::ChildDone if row["state"] == "error" => (
            "An agent failed".into(),
            format!("{name} ended with an error"),
        ),
        Kind::ChildDone => ("An agent finished".into(), format!("{name} is done")),
        Kind::TurnEnd | Kind::Routine => {
            ("Omnix finished a turn".into(), format!("{name} is done"))
        }
    }
}

/// The title and body for a `bots.routine` item `{name, status, error?}`.
pub fn routine_text(data: &Value) -> (String, String) {
    let name = data["name"].as_str().unwrap_or("A routine");
    let status = data["status"].as_str().unwrap_or("ran");
    let body = match data["error"].as_str() {
        Some(error) => format!("{name}: {status}, {error}"),
        None => format!("{name}: {status}"),
    };
    ("A routine ran".into(), body)
}

/// What the page's notices list keeps beside a toast:
/// `tauri-plugin-notification` 2.4 shows a desktop toast through
/// `notify-rust` and drops its handle, so the toast's click never reaches
/// the app; `omnix://notified` carries the session the toast is about, and
/// the page's notice opens it ("Jump to it", `ui/js/notices.js`). `kind`
/// lets the list keep a park over a routine when it is full.
pub fn notice(kind: Kind, session: &str, title: &str, body: &str) -> Value {
    let kind = match kind {
        Kind::Park => "park",
        Kind::TurnEnd => "turn_end",
        Kind::ChildDone => "child_done",
        Kind::Routine => "routine",
    };
    json!({"kind": kind, "session": session, "title": title, "body": body})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_on() -> Notifications {
        Notifications::default()
    }

    #[test]
    fn a_row_that_starts_awaiting_is_a_park() {
        let before = json!({"id": "s", "running": true, "awaiting": false});
        let row = json!({"id": "s", "running": true, "awaiting": true});
        assert_eq!(from_rows(Some(&before), &row), Some(Kind::Park));
        assert_eq!(
            from_rows(Some(&row), &row),
            None,
            "still parked is no new park"
        );
    }

    #[test]
    fn a_top_level_row_that_stops_running_is_a_turn_end_and_a_child_is_a_child_done() {
        let before = json!({"id": "s", "running": true, "parent": null});
        let row = json!({"id": "s", "running": false, "parent": null});
        assert_eq!(from_rows(Some(&before), &row), Some(Kind::TurnEnd));
        let before = json!({"id": "c", "running": true, "parent": "s"});
        let row = json!({"id": "c", "running": false, "parent": "s", "state": "done"});
        assert_eq!(from_rows(Some(&before), &row), Some(Kind::ChildDone));
    }

    #[test]
    fn a_row_seen_first_or_unchanged_notifies_nothing() {
        let row = json!({"id": "s", "running": false, "awaiting": true});
        assert_eq!(from_rows(None, &row), None);
        let idle = json!({"id": "s", "running": false});
        assert_eq!(from_rows(Some(&idle), &idle), None);
    }

    #[test]
    fn each_kind_notifies_only_unfocused_and_only_with_its_toggle_on() {
        for kind in [Kind::Park, Kind::TurnEnd, Kind::ChildDone, Kind::Routine] {
            assert!(should_notify(kind, false, &all_on()), "{kind:?}");
            assert!(!should_notify(kind, true, &all_on()), "{kind:?}");
        }
        let mut on = all_on();
        on.child_done = false;
        assert!(!should_notify(Kind::ChildDone, false, &on));
        assert!(should_notify(Kind::TurnEnd, false, &on));
        on.routine = false;
        assert!(!should_notify(Kind::Routine, false, &on));
        on.park = false;
        on.turn_end = false;
        assert!(!should_notify(Kind::Park, false, &on));
        assert!(!should_notify(Kind::TurnEnd, false, &on));
    }

    #[test]
    fn the_text_names_the_session_by_title_then_capability() {
        let row = json!({"id": "s1", "title": "Fix the build", "capability": "code"});
        let (title, body) = row_text(Kind::Park, &row);
        assert_eq!(title, "Omnix needs a decision");
        assert_eq!(body, "Fix the build is waiting on you");
        let row = json!({"id": "c1", "capability": "triage", "state": "error"});
        assert_eq!(
            row_text(Kind::ChildDone, &row).1,
            "triage ended with an error"
        );
        assert_eq!(
            row_text(Kind::TurnEnd, &json!({"id": "s9"})).1,
            "s9 is done"
        );
    }

    #[test]
    fn a_notice_carries_the_session_the_toast_is_about() {
        let row = json!({"id": "s7", "title": "Fix the build"});
        let (title, body) = row_text(Kind::Park, &row);
        assert_eq!(
            notice(Kind::Park, "s7", &title, &body),
            json!({"kind": "park", "session": "s7", "title": "Omnix needs a decision", "body": "Fix the build is waiting on you"})
        );
    }

    #[test]
    fn a_routine_item_names_the_routine_its_status_and_its_error() {
        let (title, body) = routine_text(&json!({"name": "Inbox sweep", "status": "ok"}));
        assert_eq!(
            (title.as_str(), body.as_str()),
            ("A routine ran", "Inbox sweep: ok")
        );
        let failed = json!({"name": "Inbox sweep", "status": "failed", "error": "no route"});
        assert_eq!(routine_text(&failed).1, "Inbox sweep: failed, no route");
    }
}

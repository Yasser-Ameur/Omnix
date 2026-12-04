//! The `events(id)` command: opens the SSE stream for one session on its own
//! thread and forwards each event to the webview as a Tauri event
//! `omnix://event` carrying `{session, type, data}` (4.12), while also
//! driving the mascot state and deciding whether to raise a notification
//! (`notify.rs`).

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use omnix::mascot::PetState;
use serde_json::{Value, json};
use tauri::{AppHandle, Emitter};
use tauri_plugin_notification::NotificationExt;

use crate::client::{Client, Gone};
use crate::desk::DesktopSettings;
use crate::notify;
use crate::tray;

/// One `event: <type>` / `data: <json>` pair off the wire (`docs/omnix.md` 4.10).
pub(crate) struct SseEvent {
    pub(crate) event: String,
    pub(crate) data: String,
    /// The frame's `id:`, a log item's `seq`; `None`
    /// for the header and `stream.lagged`.
    pub(crate) id: Option<u64>,
}

/// Reads one SSE frame from a buffered reader; `None` once the stream ends
/// with no frame in progress, the same shape `apps/omnix`'s client uses.
pub(crate) fn next_event<R: BufRead>(reader: &mut R) -> std::io::Result<Option<SseEvent>> {
    let mut event_name = String::new();
    let mut data_lines: Vec<String> = Vec::new();
    let mut id: Option<u64> = None;
    let mut saw_any_field = false;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if saw_any_field {
                return Ok(Some(SseEvent {
                    event: if event_name.is_empty() {
                        "message".to_string()
                    } else {
                        event_name
                    },
                    data: data_lines.join("\n"),
                    id,
                }));
            }
            continue;
        }
        saw_any_field = true;
        if let Some(v) = line.strip_prefix("event:") {
            event_name = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("data:") {
            data_lines.push(v.trim_start().to_string());
        } else if let Some(v) = line.strip_prefix("id:") {
            id = v.trim().parse().ok();
        }
    }
}

/// Each session's running follower, as its start token and stop flag:
/// starting
/// one for a session stops the one before it, so a session opened again
/// never gets its events twice. The page numbers each start, rising across
/// reloads (`ui/js/api.js`'s `startToken`), and awaits its start's answer
/// before it can send `events_stop` with that token, so a stop never
/// overtakes its start; a stop whose token is not the running one does
/// nothing; and a start that runs after a later one for the same session
/// (two `events` calls overtaking each other on the async runtime) starts
/// nothing, so it can never stop the one meant to survive.
#[derive(Default)]
pub struct Followers(Mutex<HashMap<String, Slot>>);

/// A session's newest start token and its follower's stop flag, while one
/// runs.
#[derive(Default)]
struct Slot {
    newest: u64,
    running: Option<Arc<AtomicBool>>,
}

impl Followers {
    /// The stop flag of a new follower for `id` started with `token`,
    /// stopping any earlier one; `Err` with the newest token, and nothing
    /// to spawn, when a start with a higher token came first (a later
    /// start that overtook this one, or a webview reloaded after the wall
    /// clock stepped back, which the page answers by starting again above
    /// it).
    pub fn start(&self, id: &str, token: u64) -> Result<Arc<AtomicBool>, u64> {
        let mut slots = self.0.lock().unwrap();
        let slot = slots.entry(id.to_string()).or_default();
        if token <= slot.newest {
            return Err(slot.newest);
        }
        slot.newest = token;
        let flag = Arc::new(AtomicBool::new(false));
        if let Some(old) = slot.running.replace(flag.clone()) {
            old.store(true, Ordering::Relaxed);
        }
        Ok(flag)
    }

    /// Stops `id`'s follower when `token` is the one running; anything
    /// else is a stale stop and does nothing.
    pub fn stop(&self, id: &str, token: u64) {
        let mut slots = self.0.lock().unwrap();
        if let Some(slot) = slots.get_mut(id)
            && slot.newest == token
            && let Some(flag) = slot.running.take()
        {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

/// Whether a frame is new: an item at or below `last`,
/// the newest `seq` forwarded, is a reconnect's overlap and is dropped; a
/// newer one moves `last`. A frame with no `seq` (the header,
/// `stream.lagged`) always goes on: the webview reads a lag's gap from the
/// paged log itself (`ui/js/api.js`'s `seqFollower`).
pub(crate) fn is_new(last: &mut u64, id: Option<u64>) -> bool {
    match id {
        Some(seq) if seq <= *last => false,
        Some(seq) => {
            *last = seq;
            true
        }
        None => true,
    }
}

/// Spawns the thread that follows `session_id`'s event stream from after
/// `after` (the last `seq` the webview read from the paged log), updating
/// the mascot and tray and emitting one Tauri event per new frame. A drop
/// (the network's: the server holds the stream open with a heartbeat)
/// reconnects with the same backoff `spawn_all` uses, asking with
/// `Last-Event-ID` for the items above the last `seq` forwarded, so none is
/// lost or drawn twice. A deleted session (404) ends it.
pub fn spawn(
    app: AppHandle,
    client: Client,
    session_id: String,
    after: u64,
    stop: Arc<AtomicBool>,
    mascot: Arc<Mutex<PetState>>,
    notify_on: Notify,
) {
    std::thread::spawn(move || {
        let stopped = || stop.load(Ordering::Relaxed);
        const RECONNECT_MIN: Duration = Duration::from_secs(1);
        const RECONNECT_MAX: Duration = Duration::from_secs(30);
        let mut last = after;
        let mut backoff = RECONNECT_MIN;
        while !stopped() {
            match client.open_events(&session_id, last) {
                Ok(resp) => {
                    let mut reader = BufReader::new(resp);
                    while let Ok(Some(event)) = next_event(&mut reader) {
                        if stopped() {
                            return;
                        }
                        backoff = RECONNECT_MIN;
                        if is_new(&mut last, event.id) {
                            handle_one(&app, &session_id, &event, &mascot, &notify_on);
                        }
                    }
                }
                Err(err) if err.is::<Gone>() => return,
                Err(err) => eprintln!("events for {session_id}: {err:#}, reconnecting"),
            }
            std::thread::sleep(backoff);
            backoff = std::cmp::min(backoff * 2, RECONNECT_MAX);
        }
    });
}

/// Opens the server wide `GET /events` firehose (`docs/omnix.md` 4.10)
/// on its own thread and forwards each frame to the webview
/// as `omnix://sessions` carrying `{type, data}` (`session.list` once on
/// connect, then `session.changed` per transition), the Tauri path
/// that `ui/js/api.js`'s dev-mode `openSessionsStream` mirrors. Reconnects
/// forever with the same backoff that dev-mode function already uses (1s,
/// 2s, 4s, capped at 30s, resetting once a frame actually arrives): the
/// server holds this connection open with its own heartbeat and never hangs
/// up on its own, so a drop here is always the network's, the same
/// reasoning `api.js` already recorded for the per-session stream.
///
/// Each row is also held against the one before it for its session, so a
/// park, a turn's end or a child's end raises its notification
/// (`notify::from_rows`) whichever session it is.
pub fn spawn_all(
    app: AppHandle,
    client: Client,
    window_focused: Arc<AtomicBool>,
    desktop: Arc<Mutex<DesktopSettings>>,
) {
    std::thread::spawn(move || {
        const RECONNECT_MIN: Duration = Duration::from_secs(1);
        const RECONNECT_MAX: Duration = Duration::from_secs(30);
        let mut backoff = RECONNECT_MIN;
        let mut rows: HashMap<String, Value> = HashMap::new();
        loop {
            let mut connected = false;
            if let Ok(resp) = client.open_sessions_stream() {
                let mut reader = BufReader::new(resp);
                while let Ok(Some(event)) = next_event(&mut reader) {
                    connected = true;
                    backoff = RECONNECT_MIN;
                    let data: Value = serde_json::from_str(&event.data).unwrap_or(Value::Null);
                    track_rows(&mut rows, &event.event, &data, |kind, row| {
                        let on = desktop.lock().unwrap().notifications;
                        if notify::should_notify(kind, window_focused.load(Ordering::Relaxed), &on)
                        {
                            let (title, body) = notify::row_text(kind, row);
                            toast(
                                &app,
                                kind,
                                row["id"].as_str().unwrap_or_default(),
                                &title,
                                &body,
                            );
                        }
                    });
                    let _ = app.emit(
                        "omnix://sessions",
                        json!({"type": event.event, "data": data}),
                    );
                }
            }
            if !connected {
                backoff = std::cmp::min(backoff * 2, RECONNECT_MAX);
            }
            std::thread::sleep(backoff);
        }
    });
}

/// Shows a native toast and hands the page its notice
/// (`notify::notice`): the toast's click is never delivered, so the page's
/// notices list is where "Jump to it" opens the session.
fn toast(app: &AppHandle, kind: notify::Kind, session: &str, title: &str, body: &str) {
    let _ = app.notification().builder().title(title).body(body).show();
    let _ = app.emit_to(
        "main",
        "omnix://notified",
        notify::notice(kind, session, title, body),
    );
}

/// Keeps `rows` current from one firehose frame: a `session.list` replaces
/// them all and notifies nothing, a `session.changed` row is weighed
/// against the one before it and `raise`d when it means something, a
/// `session.deleted` drops its row.
fn track_rows(
    rows: &mut HashMap<String, Value>,
    event: &str,
    data: &Value,
    mut raise: impl FnMut(notify::Kind, &Value),
) {
    match event {
        "session.list" => {
            rows.clear();
            for row in data.as_array().into_iter().flatten() {
                if let Some(id) = row["id"].as_str() {
                    rows.insert(id.to_string(), row.clone());
                }
            }
        }
        "session.changed" => {
            if let Some(id) = data["id"].as_str() {
                if let Some(kind) = notify::from_rows(rows.get(id), data) {
                    raise(kind, data);
                }
                rows.insert(id.to_string(), data.clone());
            }
        }
        "session.deleted" => {
            if let Some(id) = data["id"].as_str() {
                rows.remove(id);
            }
        }
        _ => {}
    }
}

/// Where one frame goes: the main webview, the tray and the mascot overlay,
/// and a routine's notification. `AppSink` is the app's; the tests count.
pub(crate) trait Sink {
    /// `omnix://event`'s payload, already JSON.
    fn event(&self, payload: String);
    /// The tray's tooltip and `omnix://mascot`'s payload.
    fn mascot(&self, tooltip: &str, payload: Value);
    /// A `bots.routine` item's data, and the session whose stream it came
    /// through.
    fn routine(&self, session: &str, data: &Value);
}

struct AppSink<'a> {
    app: &'a AppHandle,
    notify_on: &'a Notify,
}

impl Sink for AppSink<'_> {
    // The main window alone draws sessions; the overlay never hears a
    // delta.
    fn event(&self, payload: String) {
        let _ = self.app.emit_str_to("main", "omnix://event", payload);
    }

    fn mascot(&self, tooltip: &str, payload: Value) {
        if let Some(tray_handle) = self.app.tray_by_id("omnix-tray") {
            let _ = tray_handle.set_tooltip(Some(tooltip));
        }
        let _ = self.app.emit("omnix://mascot", payload);
    }

    // A park, a turn's end and a child's end notify from the firehose
    // (`spawn_all`); a routine's item only ever reaches this stream.
    fn routine(&self, session: &str, data: &Value) {
        let on = self.notify_on.desktop.lock().unwrap().notifications;
        if notify::should_notify(
            notify::Kind::Routine,
            self.notify_on.window_focused.load(Ordering::Relaxed),
            &on,
        ) {
            let (title, body) = notify::routine_text(data);
            toast(self.app, notify::Kind::Routine, session, &title, &body);
        }
    }
}

fn handle_one(
    app: &AppHandle,
    session_id: &str,
    event: &SseEvent,
    mascot: &Arc<Mutex<PetState>>,
    notify_on: &Notify,
) {
    forward(session_id, event, mascot, &AppSink { app, notify_on });
}

/// The frame's data goes on as the server wrote
/// it, never parsed and written again, and the tray and the overlay move
/// only when the mascot's state changes, not once per delta.
pub(crate) fn forward(
    session_id: &str,
    event: &SseEvent,
    mascot: &Mutex<PetState>,
    sink: &impl Sink,
) {
    // Every item's data is a JSON object, passed on as written; anything
    // else (the server sends none) is parsed and written again, so the payload is always
    // JSON and a bad frame reads as null instead of an invalid event.
    let trimmed = event.data.trim();
    let parsed;
    let data = if trimmed.starts_with('{') {
        trimmed
    } else {
        parsed = serde_json::from_str::<Value>(trimmed)
            .unwrap_or(Value::Null)
            .to_string();
        parsed.as_str()
    };
    let seq = event.id.map_or("null".to_string(), |s| s.to_string());
    sink.event(format!(
        r#"{{"session":{},"type":{},"data":{data},"seq":{seq}}}"#,
        Value::from(session_id),
        Value::from(event.event.as_str()),
    ));

    if let Some(state) = PetState::from_event(&event.event) {
        let mut guard = mascot.lock().unwrap();
        if *guard != state {
            *guard = state;
            drop(guard);
            // The overlay panel's one state source (`mascot.rs`'s
            // `PetState`, `bubble`, and the strip `state_slug` names):
            // whichever session's event just moved the mascot is, by
            // construction, the newest one to have done so (the
            // bubble text is the newest session's).
            sink.mascot(
                &tray::tooltip_for(state),
                json!({"session": session_id, "state": tray::state_slug(state), "bubble": omnix::mascot::bubble(state)}),
            );
        }
    }

    if event.event == "bots.routine" {
        sink.routine(
            session_id,
            &serde_json::from_str(data).unwrap_or(Value::Null),
        );
    }
}

/// What a session's follower needs to decide on a notification.
pub struct Notify {
    pub window_focused: Arc<AtomicBool>,
    pub desktop: Arc<Mutex<DesktopSettings>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A log item's frame carries its `seq` as `id:`; the header and
    /// `stream.lagged` carry none.
    #[test]
    fn a_frame_reads_its_id_as_the_items_seq() {
        let mut reader = Cursor::new(
            "id: 7\nevent: text.delta\ndata: {\"text\":\"a\"}\n\nevent: stream.lagged\ndata: {\"from\":7,\"to\":9}\n\n",
        );
        let first = next_event(&mut reader).unwrap().unwrap();
        assert_eq!((first.event.as_str(), first.id), ("text.delta", Some(7)));
        let lag = next_event(&mut reader).unwrap().unwrap();
        assert_eq!((lag.event.as_str(), lag.id), ("stream.lagged", None));
    }

    /// A second follower for a session stops the first; its own token
    /// stops it.
    #[test]
    fn starting_a_follower_again_stops_the_one_before_it() {
        let followers = Followers::default();
        let first = followers.start("s1", 1).unwrap();
        let other = followers.start("s2", 2).unwrap();
        let second = followers.start("s1", 3).unwrap();
        assert!(first.load(Ordering::Relaxed));
        assert!(!second.load(Ordering::Relaxed));
        followers.stop("s1", 3);
        assert!(second.load(Ordering::Relaxed));
        assert!(!other.load(Ordering::Relaxed));
    }

    /// The page sends a stop only with the token its start answered, so a
    /// stop cannot run before its start; a stop for an older start (the
    /// close of a session reopened since) leaves the running follower
    /// alone, and a second stop is a no-op.
    #[test]
    fn a_stop_that_arrives_before_its_start_keeps_the_follower_from_running() {
        let followers = Followers::default();
        followers.stop("s1", 1);
        let old = followers.start("s1", 1).unwrap();
        let new = followers.start("s1", 2).unwrap();
        assert!(old.load(Ordering::Relaxed), "the reopen stops the first");
        followers.stop("s1", 1);
        assert!(!new.load(Ordering::Relaxed), "a stale stop does nothing");
        followers.stop("s1", 2);
        followers.stop("s1", 2);
        assert!(new.load(Ordering::Relaxed), "its own token stops it");
        let again = followers.start("s1", 3).unwrap();
        assert!(
            !again.load(Ordering::Relaxed),
            "no stop is left for a later start"
        );
    }

    /// Two starts for one session that run out of order: the later one
    /// survives, the earlier one starts nothing, and its stop leaves the
    /// survivor running.
    #[test]
    fn a_start_overtaken_by_a_later_one_starts_nothing() {
        let followers = Followers::default();
        let later = followers.start("s1", 2).unwrap();
        assert_eq!(followers.start("s1", 1).err(), Some(2));
        followers.stop("s1", 1);
        assert!(!later.load(Ordering::Relaxed));
        followers.stop("s1", 2);
        assert_eq!(
            followers.start("s1", 1).err(),
            Some(2),
            "a stopped session keeps its newest token, and names it"
        );
        assert!(later.load(Ordering::Relaxed));
        assert!(followers.start("s1", 3).is_ok(), "a start above it runs");
    }

    /// A snapshot raises nothing; a row that parks after it raises a park,
    /// one that ends after running a turn end, and a deleted row is gone.
    #[test]
    fn the_firehose_rows_raise_a_park_and_a_turn_end_but_never_the_snapshot() {
        let mut rows = HashMap::new();
        let mut raised = Vec::new();
        let list = serde_json::json!([{"id": "s", "running": true, "awaiting": true}]);
        track_rows(&mut rows, "session.list", &list, |k, _| raised.push(k));
        assert!(raised.is_empty());
        let running = serde_json::json!({"id": "s", "running": true, "awaiting": false});
        track_rows(&mut rows, "session.changed", &running, |k, _| {
            raised.push(k)
        });
        let parked = serde_json::json!({"id": "s", "running": true, "awaiting": true});
        track_rows(&mut rows, "session.changed", &parked, |k, _| raised.push(k));
        let ended = serde_json::json!({"id": "s", "running": false, "awaiting": false});
        track_rows(&mut rows, "session.changed", &running, |k, _| {
            raised.push(k)
        });
        track_rows(&mut rows, "session.changed", &ended, |k, _| raised.push(k));
        assert_eq!(raised, [notify::Kind::Park, notify::Kind::TurnEnd]);
        let gone = serde_json::json!({"id": "s"});
        track_rows(&mut rows, "session.deleted", &gone, |k, _| raised.push(k));
        assert!(rows.is_empty());
    }

    /// A thousand deltas reach the webview a
    /// thousand times, the data as written, while the tray and the overlay
    /// move once, on the state change.
    #[test]
    fn deltas_forward_raw_and_move_the_mascot_only_on_a_change() {
        use std::cell::RefCell;
        #[derive(Default)]
        struct Counting {
            events: RefCell<Vec<String>>,
            mascots: RefCell<Vec<String>>,
            routines: RefCell<Vec<(String, Value)>>,
        }
        impl Sink for Counting {
            fn event(&self, payload: String) {
                self.events.borrow_mut().push(payload);
            }
            fn mascot(&self, tooltip: &str, _: Value) {
                self.mascots.borrow_mut().push(tooltip.to_string());
            }
            fn routine(&self, session: &str, data: &Value) {
                self.routines
                    .borrow_mut()
                    .push((session.to_string(), data.clone()));
            }
        }
        let sink = Counting::default();
        let mascot = Mutex::new(PetState::Idle);
        let frame = |event: &str, data: &str, id| SseEvent {
            event: event.to_string(),
            data: data.to_string(),
            id,
        };
        for seq in 0..1000 {
            forward(
                "s\"1",
                &frame("text.delta", r#"{"text": "a b"}"#, Some(seq)),
                &mascot,
                &sink,
            );
        }
        forward(
            "s\"1",
            &frame("bots.routine", r#"{"name":"r"}"#, None),
            &mascot,
            &sink,
        );
        forward("s\"1", &frame("session", "", None), &mascot, &sink);
        forward("s\"1", &frame("odd", "not json", None), &mascot, &sink);
        forward("s\"1", &frame("odd", "[1, 2]", None), &mascot, &sink);
        let events = sink.events.borrow();
        assert_eq!(events.len(), 1004);
        let odd: Vec<Value> = events[1002..]
            .iter()
            .map(|e| serde_json::from_str::<Value>(e).expect("always JSON")["data"].clone())
            .collect();
        assert_eq!(odd, [Value::Null, json!([1, 2])]);
        let first: Value = serde_json::from_str(&events[0]).unwrap();
        assert_eq!(
            first,
            json!({"session": "s\"1", "type": "text.delta", "data": {"text": "a b"}, "seq": 0})
        );
        assert!(
            events[0].contains(r#""data":{"text": "a b"}"#),
            "the data goes on as written"
        );
        let empty: Value = serde_json::from_str(&events[1001]).unwrap();
        assert_eq!(
            (empty["data"].clone(), empty["seq"].clone()),
            (Value::Null, Value::Null)
        );
        assert_eq!(sink.mascots.borrow().len(), 1);
        assert_eq!(
            *sink.routines.borrow(),
            [("s\"1".to_string(), json!({"name": "r"}))],
            "a routine's notice knows the session it came through"
        );
    }

    /// A reconnect's overlap (an item at or below the last `seq` sent on)
    /// is dropped; a frame with no `seq` always goes on.
    #[test]
    fn an_item_at_or_below_the_last_seq_is_not_forwarded_twice() {
        let mut last = 4;
        assert!(!is_new(&mut last, Some(3)));
        assert!(!is_new(&mut last, Some(4)));
        assert!(is_new(&mut last, Some(5)));
        assert_eq!(last, 5);
        assert!(is_new(&mut last, None));
        assert_eq!(last, 5);
    }
}

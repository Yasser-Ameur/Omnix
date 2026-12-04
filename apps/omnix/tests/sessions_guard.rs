//! The usage guard's plan gate across a restart. A plan reading
//! the previous process wrote (`<home>/plan.json`, written the moment a
//! reading moves, so a kill loses nothing) holds the first turn of the
//! next one, and a server without `usage_guard` ignores it.

mod sessions_support;

use httpmock::MockServer;
use serde_json::{Value, json};
use sessions_support::{Server, start, text_stream};

const GUARDED: &str = "[server]\nusage_guard = { jump_percent = 25, window_secs = 120 }";

fn seeded(home: &std::path::Path) {
    let later = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let now = later - 3600;
    std::fs::write(
        home.join("plan.json"),
        json!([["local", "five_hour", 85.0, later, now]]).to_string(),
    )
    .unwrap();
}

fn answering(mock: &MockServer) {
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_stream("ok"));
    });
}

fn turn(server: &Server) -> String {
    let id = server.create(None);
    let (status, answer) = server.post(&format!("/sessions/{id}/turns"), &json!({"text": "go"}));
    assert_eq!(status, 202, "{answer}");
    id
}

#[test]
fn a_plan_reading_from_before_a_kill_holds_the_first_turn() {
    let mock = MockServer::start();
    answering(&mock);
    let server = start(&mock.base_url(), GUARDED, seeded);
    let id = turn(&server);
    let items = server.until_item(&id, "approval.needed");
    let asked = items
        .iter()
        .find(|i| i["item"] == "approval.needed")
        .unwrap();
    assert_eq!(asked["data"]["kind"], "guard", "{asked}");
    assert!(
        asked["data"]["reason"]
            .as_str()
            .unwrap()
            .contains("85 percent"),
        "{asked}"
    );
    assert!(
        !items.iter().any(|i| i["item"] == "assistant"),
        "nothing was sent while held"
    );
}

#[test]
fn without_the_guard_the_same_file_changes_nothing() {
    let mock = MockServer::start();
    answering(&mock);
    let server = start(&mock.base_url(), "", seeded);
    let id = turn(&server);
    let row = server.row_until(&id, |r| r["running"] == false);
    assert_eq!(row["state"], "done", "{row}");
    let items: Vec<Value> = server.items(&id);
    assert!(!items.iter().any(|i| i["item"] == "approval.needed"));
}

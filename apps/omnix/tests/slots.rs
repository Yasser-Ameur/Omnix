//! Prompt slots (`docs/omnix.md` 4.10's "Prompt slots"): the
//! real `omnix serve` answering `GET /slots`, `PUT /slots/{n}` and
//! `DELETE /slots/{n}` over `<home>/slots.json`, its 400s, a garbled file
//! left alone, and a phone (named by the forwarded phone header, as the
//! remote listener names it) reading but never writing without `approve`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Server {
    child: Child,
    home: tempfile::TempDir,
    _user: tempfile::TempDir,
    port: u16,
    token: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const READER: &str = "phone-read";
const APPROVER: &str = "phone-approve";

/// `omnix serve --port 0` on a fresh home holding two paired phones, one
/// with `read` and `steer`, one with `approve` too.
fn start() -> Server {
    let user = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        r#"
        [providers.local]
        base_url = "http://127.0.0.1:1"

        [routes.default]
        candidates = [{ provider = "local", model = "test-model" }]
        "#,
    )
    .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let device = |id: &str, scope: &[&str]| json!({"id": id, "name": id, "scope": scope, "sha256": "", "created": now, "last_seen": now});
    std::fs::create_dir_all(home.path().join("remote")).unwrap();
    std::fs::write(
        home.path().join("remote/devices.json"),
        json!({"devices": [
            device(READER, &["read", "steer"]),
            device(APPROVER, &["read", "steer", "approve"]),
        ]})
        .to_string(),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_omnix"))
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let (port, token) = wait_for_boot(home.path());
    Server {
        child,
        home,
        _user: user,
        port,
        token,
    }
}

fn wait_for_boot(home: &Path) -> (u16, String) {
    let start = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(home.join("serve.json"))
            && let Ok(v) = serde_json::from_str::<Value>(&text)
        {
            return (
                v["port"].as_u64().unwrap() as u16,
                v["token"].as_str().unwrap().to_string(),
            );
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "omnix serve never wrote serve.json"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Server {
    /// One request on the loopback listener, as `phone` when one is named.
    fn call(&self, method: &str, path: &str, body: &str, phone: Option<&str>) -> (u16, Value) {
        let header = phone.map_or(String::new(), |p| format!("X-Omnix-Phone: {p}\r\n"));
        let raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\n{header}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            self.token,
            body.len()
        );
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        // The bound only guards a hang; a loaded machine answers well inside it.
        s.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
        s.write_all(raw.as_bytes()).unwrap();
        let mut buf = Vec::new();
        let _ = s.read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf).to_string();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head
            .split(' ')
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (status, serde_json::from_str(body).unwrap_or(Value::Null))
    }

    fn desk(&self, method: &str, path: &str, body: &str) -> (u16, Value) {
        self.call(method, path, body, None)
    }
}

fn slot(body: &Value, n: usize) -> &Value {
    &body["slots"][n - 1]
}

#[test]
fn a_slot_round_trips_through_the_file_and_a_delete_empties_it() {
    let server = start();
    let (status, empty) = server.desk("GET", "/slots", "");
    assert_eq!(status, 200, "{empty}");
    let slots = empty["slots"].as_array().unwrap();
    assert_eq!(slots.len(), 10);
    for (i, s) in slots.iter().enumerate() {
        assert_eq!(s, &json!({"n": i + 1, "text": "", "name": null}));
    }

    let (status, put) = server.desk("PUT", "/slots/3", r#"{"text": "hello\nworld "}"#);
    assert_eq!(status, 200, "{put}");
    assert_eq!(
        slot(&put, 3),
        &json!({"n": 3, "text": "hello\nworld ", "name": null})
    );
    let (status, named) = server.desk(
        "PUT",
        "/slots/10",
        r#"{"text": "/compact", "name": "squash"}"#,
    );
    assert_eq!(status, 200, "{named}");
    assert_eq!(slot(&named, 10)["name"], "squash");
    assert_eq!(
        slot(&named, 3)["text"],
        "hello\nworld ",
        "the other slot kept"
    );

    // The file holds what the route answered, and a GET reads it back.
    let on_disk: Value =
        serde_json::from_slice(&std::fs::read(server.home.path().join("slots.json")).unwrap())
            .unwrap();
    assert_eq!(on_disk, named);
    let (_, read) = server.desk("GET", "/slots", "");
    assert_eq!(read, named);

    let (status, cleared) = server.desk("DELETE", "/slots/3", "");
    assert_eq!(status, 200, "{cleared}");
    assert_eq!(
        slot(&cleared, 3),
        &json!({"n": 3, "text": "", "name": null})
    );
    assert_eq!(slot(&cleared, 10)["text"], "/compact");
    let (status, again) = server.desk("DELETE", "/slots/3", "");
    assert_eq!(
        (status, &again),
        (200, &cleared),
        "an empty slot stays empty"
    );
}

#[test]
fn a_bad_number_a_bad_body_and_an_empty_text_are_each_a_400() {
    let server = start();
    // Digits only and no leading zero, so `+3` and `03`
    // name no slot (a 400, the route's own refusal, not a 404).
    for n in ["0", "11", "x", "-1", "3.0", "+3", "03", "003", "010"] {
        let (status, refused) = server.desk("PUT", &format!("/slots/{n}"), r#"{"text": "a"}"#);
        assert_eq!(status, 400, "{n}: {refused}");
        assert_eq!(refused["error"], "a slot is numbered 1 to 10", "{n}");
        let (status, refused) = server.desk("DELETE", &format!("/slots/{n}"), "");
        assert_eq!(
            (status, refused["error"].as_str()),
            (400, Some("a slot is numbered 1 to 10"))
        );
    }
    // `PUT /slots/` has no number segment, so no slot route takes it: the
    // server's fallback 404.
    let (status, missing) = server.desk("PUT", "/slots/", r#"{"text": "a"}"#);
    assert_eq!((status, &missing), (404, &json!({"error": "not found"})));
    for body in [
        "",
        "not json",
        "[]",
        r#"{"name": "x"}"#,
        r#"{"text": 3}"#,
        r#"{"text": "a", "name": 3}"#,
    ] {
        let (status, refused) = server.desk("PUT", "/slots/1", body);
        assert_eq!(status, 400, "{body}: {refused}");
        assert_eq!(refused["error"], "the body is {text, name?}", "{body}");
    }
    for text in ["", "  \n\t"] {
        let body = json!({ "text": text }).to_string();
        let (status, refused) = server.desk("PUT", "/slots/1", &body);
        assert_eq!(status, 400, "{refused}");
        assert_eq!(refused["error"], "a slot's text is empty");
    }
    assert!(
        !server.home.path().join("slots.json").exists(),
        "no refused write made the file"
    );
    // ASCII whitespace only, as both clients trim, so a
    // text of U+0085 alone is a text.
    let (status, kept) = server.desk("PUT", "/slots/2", r#"{"text": "\u0085"}"#);
    assert_eq!(status, 200, "{kept}");
    assert_eq!(slot(&kept, 2)["text"], "\u{85}");
}

#[test]
fn a_file_of_the_wrong_shape_is_a_500_and_never_overwritten() {
    let server = start();
    let path = server.home.path().join("slots.json");
    // Exactly ten entries, `n` 1 to 10 in order.
    let ten = |n_of: &dyn Fn(usize) -> usize| {
        let entries: Vec<Value> = (1..=10)
            .map(|i| json!({"n": n_of(i), "text": "", "name": null}))
            .collect();
        json!({ "slots": entries }).to_string()
    };
    let duplicate = ten(&|i| if i == 2 { 1 } else { i });
    let reversed = ten(&|i| 11 - i);
    let nine = {
        let entries: Vec<Value> = (1..=9)
            .map(|i| json!({"n": i, "text": "", "name": null}))
            .collect();
        json!({ "slots": entries }).to_string()
    };
    for body in [
        r#"{"slots": []}"#,
        r#"{"slots": [{"n": 1, "text": "a", "name": null}]}"#,
        duplicate.as_str(),
        reversed.as_str(),
        nine.as_str(),
        r#"{"slots": "x"}"#,
        r#"[]"#,
        r#"{"other": []}"#,
        r#"{"slots": [{"n": 1, "text": 5, "name": null}]}"#,
        r#"{"slots": [{"n": 11, "text": "a", "name": null}]}"#,
        r#"{"slots": [{"n": 1, "text": "a", "name": 3}]}"#,
        r#"{"slots": [7]}"#,
    ] {
        std::fs::write(&path, body).unwrap();
        let (status, refused) = server.desk("GET", "/slots", "");
        assert_eq!(status, 500, "{body}: {refused}");
        assert!(
            refused["error"]
                .as_str()
                .unwrap()
                .contains("does not parse"),
            "{refused}"
        );
        let (status, _) = server.desk("PUT", "/slots/1", r#"{"text": "a"}"#);
        assert_eq!(status, 500, "{body}");
        let (status, _) = server.desk("DELETE", "/slots/1", "");
        assert_eq!(status, 500, "{body}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
    }
}

#[test]
fn a_garbled_file_is_a_500_and_never_overwritten() {
    let server = start();
    let path = server.home.path().join("slots.json");
    std::fs::write(&path, "{ not json").unwrap();
    let (status, refused) = server.desk("GET", "/slots", "");
    assert_eq!(status, 500, "{refused}");
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("does not parse")
    );
    let (status, _) = server.desk("PUT", "/slots/1", r#"{"text": "a"}"#);
    assert_eq!(status, 500);
    let (status, _) = server.desk("DELETE", "/slots/1", "");
    assert_eq!(status, 500);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
}

#[test]
fn a_phone_without_approve_reads_the_slots_but_never_writes_them() {
    let server = start();
    server.desk("PUT", "/slots/2", r#"{"text": "from the desk"}"#);
    let (status, read) = server.call("GET", "/slots", "", Some(READER));
    assert_eq!(status, 200, "{read}");
    assert_eq!(slot(&read, 2)["text"], "from the desk");
    for (method, body) in [("PUT", r#"{"text": "phone"}"#), ("DELETE", "")] {
        let (status, refused) = server.call(method, "/slots/2", body, Some(READER));
        assert_eq!(status, 403, "{method}: {refused}");
        assert!(refused["error"].as_str().unwrap().contains("approve"));
    }
    let (_, kept) = server.desk("GET", "/slots", "");
    assert_eq!(slot(&kept, 2)["text"], "from the desk");
    let (status, written) = server.call("PUT", "/slots/2", r#"{"text": "phone"}"#, Some(APPROVER));
    assert_eq!(status, 200, "{written}");
    assert_eq!(slot(&written, 2)["text"], "phone");
    let (status, _) = server.call("DELETE", "/slots/2", "", Some(APPROVER));
    assert_eq!(status, 200);
    let (status, _) = server.call("GET", "/slots", "", Some("no-such-phone"));
    assert_eq!(status, 403, "an unknown phone reads nothing");
}

//! Run folder retention at boot against the real `omnix serve`:
//! `[server] keep_days` and `keep_bytes` remove archived, unpinned run
//! folders that sat idle, oldest first, and nothing else.

mod sessions_support;

use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use sessions_support::{Server, fixture_id, start, write_log};

const DAY: u64 = 24 * 60 * 60;

/// A finished session `days_old` days idle, archived and pinned as asked,
/// padded to `pad` bytes so a size cap has something to count.
fn fixture(runs: &Path, days_old: u64, archived: bool, pinned: bool, pad: usize) -> String {
    let id = fixture_id();
    write_log(
        runs,
        &id,
        "/work/alpha",
        None,
        None,
        &[
            ("user", json!({"text": "hi"})),
            (
                "turn.done",
                json!({"stop": {"type": "end_turn"}, "ts": "1700000003"}),
            ),
        ],
    );
    let dir = runs.join(&id);
    std::fs::write(dir.join("pad"), vec![b'x'; pad]).unwrap();
    if archived || pinned {
        std::fs::write(
            dir.join("flags.json"),
            json!({"archived": archived, "pinned": pinned}).to_string(),
        )
        .unwrap();
    }
    // The log's and the flags file's time both count towards a session's age.
    for name in ["log.jsonl", "flags.json"] {
        if let Ok(file) = std::fs::OpenOptions::new().write(true).open(dir.join(name)) {
            file.set_modified(SystemTime::now() - Duration::from_secs(days_old * DAY))
                .unwrap();
        }
    }
    id
}

fn listed(server: &Server, id: &str) -> bool {
    ["/sessions", "/sessions?archived=true"].iter().any(|path| {
        let (_, rows) = server.get(path);
        rows.as_array().unwrap().iter().any(|r| r["id"] == id)
    })
}

/// The retention pass runs beside the accept loop, so a test waits for the
/// folder to go rather than for the boot line.
fn wait_gone(server: &Server, id: &str) {
    let start = Instant::now();
    while server.runs().join(id).exists() {
        assert!(start.elapsed() < Duration::from_secs(30), "{id} never went");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!listed(server, id), "{id} still listed");
}

/// Waits for the sweep's own record, so "stays" is asserted after the
/// sweep has finished and not while it may still run.
fn wait_sweep(server: &Server) {
    let start = Instant::now();
    while !server.home().join("retention.json").exists() {
        assert!(start.elapsed() < Duration::from_secs(30), "no sweep record");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn runs_in(home: &Path) -> std::path::PathBuf {
    let runs = home.join("runs");
    std::fs::create_dir_all(&runs).unwrap();
    runs
}

#[test]
fn boot_removes_an_old_archived_session_and_keeps_every_other_kind() {
    let (mut old, mut pinned, mut open, mut young) =
        (String::new(), String::new(), String::new(), String::new());
    let server = start("http://127.0.0.1:1", "", |home| {
        let runs = runs_in(home);
        old = fixture(&runs, 200, true, false, 10);
        pinned = fixture(&runs, 200, true, true, 10);
        open = fixture(&runs, 200, false, false, 10);
        young = fixture(&runs, 3, true, false, 10);
    });
    wait_gone(&server, &old);
    wait_sweep(&server);
    for id in [&pinned, &open, &young] {
        assert!(server.runs().join(id).exists(), "{id} must stay");
    }
    let (status, _) = server.get(&format!("/sessions/{old}"));
    assert_eq!(status, 404);
}

#[test]
fn keep_days_zero_keeps_everything() {
    let mut old = String::new();
    let server = start("http://127.0.0.1:1", "[server]\nkeep_days = 0\n", |home| {
        old = fixture(&runs_in(home), 400, true, false, 10);
    });
    std::thread::sleep(Duration::from_millis(500));
    assert!(server.runs().join(&old).exists());
    assert!(listed(&server, &old));
}

#[test]
fn keep_bytes_trims_the_oldest_archived_sessions_first() {
    let (mut oldest, mut middle, mut newest) = (String::new(), String::new(), String::new());
    let server = start(
        "http://127.0.0.1:1",
        "[server]\nkeep_days = 0\nkeep_bytes = 25000\n",
        |home| {
            let runs = runs_in(home);
            oldest = fixture(&runs, 30, true, false, 10_000);
            middle = fixture(&runs, 20, true, false, 10_000);
            newest = fixture(&runs, 10, true, false, 10_000);
        },
    );
    wait_gone(&server, &oldest);
    wait_sweep(&server);
    assert!(server.runs().join(&middle).exists());
    assert!(server.runs().join(&newest).exists());
}

#[test]
fn the_sessions_listing_is_unchanged_for_what_stays() {
    let mut open = String::new();
    let server = start("http://127.0.0.1:1", "", |home| {
        open = fixture(&runs_in(home), 200, false, false, 10);
    });
    let (status, rows) = server.get("/sessions");
    assert_eq!(status, 200);
    let row: &Value = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == open.as_str())
        .expect("listed");
    assert_eq!(row["archived"], false);
}

#[test]
fn doctor_carries_the_last_sweep_after_one_ran() {
    let mut old = String::new();
    let server = start("http://127.0.0.1:1", "", |home| {
        old = fixture(&runs_in(home), 200, true, false, 10);
    });
    wait_gone(&server, &old);
    wait_sweep(&server);
    let (status, doctor) = server.get("/doctor");
    assert_eq!(status, 200);
    let record: Value = serde_json::from_str(
        &std::fs::read_to_string(server.home().join("retention.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(doctor["retention"], record);
    assert_eq!(doctor["retention"]["deleted"], 1);
}

#[test]
fn doctor_retention_is_null_on_a_fresh_home() {
    let server = start("http://127.0.0.1:1", "[server]\nkeep_days = 0\n", |_| {});
    let (status, doctor) = server.get("/doctor");
    assert_eq!(status, 200);
    assert!(
        doctor.get("retention").is_some_and(Value::is_null),
        "{doctor}"
    );
}

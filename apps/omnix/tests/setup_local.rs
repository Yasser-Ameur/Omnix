//! `omnix setup local` against a stand-in that behaves like Ollama: it
//! lists one model and answers 404 for any model it did not list, so a
//! probe that asks with a made-up name reads as an unreachable server.

use std::process::Command;

use httpmock::MockServer;
use serde_json::{Value, json};

fn setup_local(base_url: &str) -> (String, tempfile::TempDir) {
    let home = tempfile::tempdir().unwrap();
    let user = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_omnix"))
        .args(["setup", "local", "--base-url", base_url])
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    (String::from_utf8(out.stdout).unwrap(), home)
}

#[test]
fn setup_local_probes_with_a_model_the_server_listed() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(httpmock::Method::GET).path("/v1/models");
        then.status(200)
            .json_body(json!({"object": "list", "data": [{"id": "qwen3:8b"}]}));
    });
    let listed = server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|r| {
                let b: Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                b["model"] == "qwen3:8b"
            });
        then.status(200).json_body(json!({
            "choices": [{"message": {"content": ""}, "finish_reason": "length"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        }));
    });
    // httpmock answers 404 to any request no mock matches, as Ollama does
    // for a model it has not pulled.
    let (stdout, home) = setup_local(&server.base_url());
    listed.assert();
    assert_eq!(
        stdout,
        "omnix setup local: 1 model listed; endpoint reachable\n"
    );
    let cached: Vec<String> =
        serde_json::from_slice(&std::fs::read(home.path().join("local-models.json")).unwrap())
            .unwrap();
    assert_eq!(cached, ["qwen3:8b"]);
}

#[test]
fn setup_local_says_so_when_the_server_lists_no_model() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(httpmock::Method::GET).path("/v1/models");
        then.status(200)
            .json_body(json!({"object": "list", "data": []}));
    });
    let chat = server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(404);
    });
    let (stdout, _home) = setup_local(&server.base_url());
    chat.assert_calls(0);
    assert_eq!(
        stdout,
        "omnix setup local: the server lists no models; pull one on it, then run this again\n"
    );
}

//! `omnix models`: the flat model list, config only. The bar is
//! Gemini CLI's `--list-models`, measured here as equality with the
//! candidates `omnix routes` prints, on a scratch config and an empty home.

use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};

fn omnix(home: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_omnix"))
        .env("OMNIX_HOME", home)
        .env("OMNIX_USER_HOME", home)
        .args(args)
        .output()
        .expect("run the omnix binary");
    assert!(
        out.status.success(),
        "omnix {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// Two routes sharing one candidate, a subscription transport, a local model
/// and a priced API model, so every efforts and price shape is on the list.
fn scratch_home() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        r#"
        [routes.default]
        candidates = [
            { provider = "anthropic", model = "claude-sonnet-5", effort = "medium" },
            { provider = "claude_code", model = "sonnet" },
            { provider = "claude_code", model = "haiku" },
            { provider = "claude_code", model = "claude-fable-5-1" },
            { provider = "local", model = "qwen-test" },
        ]

        [routes.review]
        candidates = [
            { provider = "openai", model = "gpt-5" },
            { provider = "anthropic", model = "claude-sonnet-5" },
        ]
        "#,
    )
    .unwrap();
    home
}

/// `provider` and `model` of each candidate line `omnix routes` prints,
/// in order, a pair two routes share once.
fn routes_pairs(text: &str) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    for line in text.lines().filter(|l| l.starts_with("  ")) {
        let (head, rest) = line.trim().split_once(" / ").expect("a candidate line");
        let provider = head.split_whitespace().next().unwrap().to_string();
        let model = rest.split_once(" price=").unwrap().0.to_string();
        if !pairs.contains(&(provider.clone(), model.clone())) {
            pairs.push((provider, model));
        }
    }
    pairs
}

fn models_pairs(rows: &Value) -> Vec<(String, String)> {
    rows.as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["provider"].as_str().unwrap().to_string(),
                r["model"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn models_json_equals_the_flattened_candidates_of_routes() {
    let home = scratch_home();
    let routes = routes_pairs(&omnix(home.path(), &["routes"]));
    assert_eq!(routes.len(), 6, "six distinct pairs: {routes:?}");
    let rows: Value = serde_json::from_str(&omnix(home.path(), &["models", "--json"])).unwrap();
    assert_eq!(models_pairs(&rows), routes);
    for row in rows.as_array().unwrap() {
        assert!(row["efforts"].is_array(), "{row}");
        assert!(row.get("context_window").is_some(), "{row}");
        assert!(row.get("price").is_some(), "{row}");
    }
    let sonnet = &rows[0];
    assert_eq!(
        sonnet["efforts"],
        json!(["low", "medium", "high", "xhigh", "max"])
    );
    assert!(sonnet["context_window"].as_u64().unwrap() > 0, "{sonnet}");
    assert!(sonnet["price"]["input"].is_number(), "{sonnet}");
    let find = |p: &str| rows.as_array().unwrap().iter().find(|r| r["provider"] == p);
    assert_eq!(find("local").unwrap()["efforts"], json!([]));
    assert_eq!(find("local").unwrap()["billing"], "free");
    assert_eq!(sonnet["billing"], "token");
    let plan = find("claude_code").unwrap();
    assert_eq!(plan["billing"], "plan");
    assert!(
        plan["price"].is_null(),
        "a plan candidate is never costed: {plan}"
    );
    for row in rows.as_array().unwrap() {
        assert!(row["context_window"].as_u64().unwrap() > 0, "{row}");
        assert!(row["credits"].is_boolean(), "{row}");
    }
    // The alias is the catalog's display name for the candidate's model.
    let aliased = |m: &str| {
        rows.as_array()
            .unwrap()
            .iter()
            .find(|r| r["model"] == m)
            .unwrap()
            .clone()
    };
    assert_eq!(aliased("sonnet")["alias"], "sonnet");
    // An alias takes its id's effort levels: Haiku 4.5 takes none.
    assert_eq!(aliased("haiku")["efforts"], json!([]));
    assert!(aliased("haiku")["context_window"].as_u64().unwrap() > 0);
    assert_eq!(aliased("claude-fable-5-1")["alias"], "fable");
    assert!(aliased("claude-sonnet-5")["alias"].is_null());
    // Fable on a plan is billed to the plan and may bill usage credits.
    let fable = aliased("claude-fable-5-1");
    assert_eq!(fable["billing"], "plan");
    assert_eq!(fable["credits"], true);
    assert_eq!(aliased("sonnet")["credits"], false);
}

#[test]
fn the_provider_filter_keeps_only_that_providers_rows() {
    let home = scratch_home();
    let rows: Value = serde_json::from_str(&omnix(
        home.path(),
        &["models", "--json", "--provider", "anthropic"],
    ))
    .unwrap();
    assert_eq!(
        models_pairs(&rows),
        vec![("anthropic".to_string(), "claude-sonnet-5".to_string())]
    );
    let none = omnix(home.path(), &["models", "--json", "--provider", "nobody"]);
    assert_eq!(serde_json::from_str::<Value>(&none).unwrap(), json!([]));
}

#[test]
fn the_text_listing_names_provider_model_efforts_window_and_price() {
    let home = scratch_home();
    let text = omnix(home.path(), &["models"]);
    let line = text
        .lines()
        .find(|l| l.starts_with("anthropic/claude-sonnet-5"))
        .unwrap_or_else(|| panic!("no sonnet line in {text}"));
    assert!(line.contains("low,medium,high"), "{line}");
    assert!(line.contains("per million"), "{line}");
    let fable = text
        .lines()
        .find(|l| l.starts_with("claude_code/claude-fable-5-1"))
        .unwrap();
    assert!(fable.contains("alias fable"), "{fable}");
    assert!(fable.contains("may bill usage credits"), "{fable}");
    let local = text
        .lines()
        .find(|l| l.starts_with("local/qwen-test"))
        .unwrap();
    assert!(local.contains("free"), "{local}");
}

mod sessions_support;

/// `GET /models` answers the same flattened rows `omnix models --json`
/// prints, from the server's config, with the token every route wants.
#[test]
fn get_models_is_the_flattened_route_candidates() {
    let server = sessions_support::start("http://127.0.0.1:1", "", |_| {});
    let (status, rows) = server.get("/models");
    assert_eq!(status, 200);
    assert_eq!(
        rows,
        json!([{
            "provider": "local",
            "model": "test-model",
            "efforts": [],
            "context_window": 128000,
            "price": null,
            "billing": "free",
            "alias": null,
            "credits": false
        }])
    );
    let (status, routes) = server.get("/routes");
    assert_eq!(status, 200);
    let candidate = &routes[0]["candidates"][0];
    assert_eq!(rows[0]["provider"], candidate["provider"]);
    assert_eq!(rows[0]["model"], candidate["model"]);
    assert_eq!(rows[0]["efforts"], candidate["efforts"]);
}

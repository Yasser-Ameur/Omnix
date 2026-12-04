//! A project's MCP servers are trusted through the hooks
//! trust store, as `mcp_hash` beside `hooks_hash` (the hooks tests' shape,
//! `conventions/hooks.rs`), and the permission rules read what a server's
//! tool annotations claim.

use std::collections::HashSet;
use std::path::Path;

use omnix::conventions::hooks::{is_mcp_trusted, set_mcp_trust, set_trust, trust_store};
use omnix::conventions::permissions::{Decision, Rules};
use omnix::conventions::settings::PermissionsSettings;
use serde_json::json;

#[test]
fn project_servers_are_trusted_only_at_their_hash() {
    let omnix = tempfile::tempdir().unwrap();
    assert!(!is_mcp_trusted(omnix.path(), "/repo", "h1"));
    let at = set_mcp_trust(omnix.path(), "/repo", "h1", true).unwrap();
    assert!(at.is_some());
    assert!(is_mcp_trusted(omnix.path(), "/repo", "h1"));
    assert!(
        !is_mcp_trusted(omnix.path(), "/repo", "h2"),
        "a changed hash asks again"
    );
    assert!(
        !is_mcp_trusted(omnix.path(), "/other", "h1"),
        "trust is per folder"
    );
}

#[test]
fn an_mcp_answer_never_touches_the_hooks_answer_and_back() {
    let omnix = tempfile::tempdir().unwrap();
    set_trust(omnix.path(), "/repo", "hooks-1", true).unwrap();
    set_mcp_trust(omnix.path(), "/repo", "mcp-1", true).unwrap();
    let store = trust_store(omnix.path());
    assert_eq!(store["projects"]["/repo"]["hooks_hash"], "hooks-1");
    assert_eq!(store["projects"]["/repo"]["mcp_hash"], "mcp-1");
    // Refusing the hooks keeps the servers' trust.
    set_trust(omnix.path(), "/repo", "hooks-1", false).unwrap();
    assert!(is_mcp_trusted(omnix.path(), "/repo", "mcp-1"));
    assert!(trust_store(omnix.path())["projects"]["/repo"]["hooks_hash"].is_null());
    // Refusing the servers too leaves no entry for the folder.
    set_mcp_trust(omnix.path(), "/repo", "mcp-1", false).unwrap();
    assert_eq!(trust_store(omnix.path()), json!({"projects": {}}));
}

fn names(list: &[&str]) -> HashSet<String> {
    list.iter().map(|s| s.to_string()).collect()
}

fn rules(allow: &[&str], mode: &str) -> Rules {
    Rules::from_settings(&PermissionsSettings {
        allow: allow.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    })
    .with_mcp_hints(
        names(&["mcp__fake__echo"]),
        names(&["mcp__fake__delete_all"]),
    )
    .with_mode(mode)
}

fn decide(rules: &Rules, tool: &str) -> Decision {
    rules.decide(tool, &json!({}), Path::new("/repo"))
}

#[test]
fn a_read_only_mcp_tool_runs_unasked_under_dont_ask_and_auto_but_asks_under_default() {
    for mode in ["dontAsk", "auto"] {
        assert_eq!(
            decide(&rules(&[], mode), "mcp__fake__echo"),
            Decision::Allow,
            "{mode}"
        );
    }
    assert!(matches!(
        decide(&rules(&[], "default"), "mcp__fake__echo"),
        Decision::Ask(_)
    ));
    // An unannotated tool asks, and dontAsk turns that into a deny.
    assert!(matches!(
        decide(&rules(&[], "default"), "mcp__fake__other"),
        Decision::Ask(_)
    ));
    assert!(matches!(
        decide(&rules(&[], "dontAsk"), "mcp__fake__other"),
        Decision::Deny(_)
    ));
}

#[test]
fn a_rule_names_mcp_tools_and_a_destructive_one_is_forced_to_ask_under_auto() {
    let allowed = rules(&["mcp__fake__*"], "default");
    assert_eq!(decide(&allowed, "mcp__fake__other"), Decision::Allow);
    let auto = rules(&[], "auto");
    assert!(auto.asks("mcp__fake__delete_all", &json!({}), Path::new("/repo")));
    assert!(!auto.asks("mcp__fake__other", &json!({}), Path::new("/repo")));
    let default = rules(&[], "default");
    assert!(!default.asks("mcp__fake__delete_all", &json!({}), Path::new("/repo")));
}

/// A bare `mcp__server` rule names every tool of that server
/// and no other's, as Claude Code's permissions doc says; a deny then hides
/// them and an allow runs them.
#[test]
fn a_bare_server_rule_denies_or_allows_every_tool_of_that_server() {
    let deny = Rules::from_settings(&PermissionsSettings {
        deny: vec!["mcp__fake".to_string()],
        ..Default::default()
    });
    assert!(matches!(
        decide(&deny, "mcp__fake__echo"),
        Decision::Deny(_)
    ));
    assert!(matches!(decide(&deny, "mcp__fake"), Decision::Ask(_)));
    assert!(matches!(
        decide(&deny, "mcp__fakeish__echo"),
        Decision::Ask(_)
    ));
    assert!(matches!(
        decide(&deny, "mcp__other__echo"),
        Decision::Ask(_)
    ));
    let allow = rules(&["mcp__fake"], "default");
    assert_eq!(decide(&allow, "mcp__fake__other"), Decision::Allow);
    assert!(matches!(
        decide(&allow, "mcp__fakeish__x"),
        Decision::Ask(_)
    ));
}

/// A rule names a server as its tools are named, cut to
/// `[a-zA-Z0-9_-]`, and a tool exposed under a sha1 suffixed name is still
/// bound by a rule naming its plain name.
#[test]
fn a_rule_binds_the_sanitised_server_and_a_suffixed_tool_by_its_plain_name() {
    let deny = |rule: &str| {
        Rules::from_settings(&PermissionsSettings {
            deny: vec![rule.to_string()],
            ..Default::default()
        })
    };
    assert!(matches!(
        decide(&deny("mcp__my.server__*"), "mcp__my_server__x"),
        Decision::Deny(_)
    ));
    assert!(matches!(
        decide(&deny("mcp__my.server"), "mcp__my_server__x"),
        Decision::Deny(_)
    ));
    let long = "t".repeat(80);
    let exposed = omnix::mcp_client::exposed_names(&[("srv", long.as_str())])[0]
        .clone()
        .unwrap();
    let plain = format!("mcp__srv__{long}");
    assert_ne!(exposed, plain);
    let rules = deny(&plain).with_mcp_aliases([(exposed.clone(), plain)].into());
    assert!(matches!(decide(&rules, &exposed), Decision::Deny(_)));
    assert!(matches!(
        decide(&deny("mcp__srv__other"), &exposed),
        Decision::Ask(_)
    ));
}

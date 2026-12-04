//! `apply_patch` takes Codex's `*** Move to: <path>` line inside an
//! `*** Update File:` section, so a rename lands as one section the desktop
//! can show as `old → new`, the way Codex's own patch format and diff card
//! do (`codex-rs/tui/src/diff_render.rs`).

use omnix::model::ToolOutcome;
use omnix::tools::apply_patch;
use serde_json::json;

#[test]
fn an_update_with_move_to_renames_the_file_and_applies_its_hunk() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("old.txt"), "alpha\nbeta").unwrap();
    let patch = [
        "*** Begin Patch",
        "*** Update File: old.txt",
        "*** Move to: sub/new.txt",
        "@@",
        "-alpha",
        "+ALPHA",
        " beta",
        "*** End Patch",
    ]
    .join("\n");
    let out = apply_patch::call(dir.path(), &json!({ "patch": patch }));
    assert!(matches!(out, ToolOutcome::Ok(_)), "move refused: {out:?}");
    assert!(!dir.path().join("old.txt").exists(), "the old path is gone");
    let moved = std::fs::read_to_string(dir.path().join("sub/new.txt")).unwrap();
    assert_eq!(moved, "ALPHA\nbeta");
}

#[test]
fn a_move_to_outside_the_root_is_refused_and_touches_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("old.txt"), "alpha").unwrap();
    let patch = [
        "*** Begin Patch",
        "*** Update File: old.txt",
        "*** Move to: ../escaped.txt",
        "@@",
        "-alpha",
        "+ALPHA",
        "*** End Patch",
    ]
    .join("\n");
    let out = apply_patch::call(&root, &json!({ "patch": patch }));
    assert!(
        matches!(out, ToolOutcome::Denied(_)),
        "escape allowed: {out:?}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("old.txt")).unwrap(),
        "alpha"
    );
    assert!(!dir.path().join("escaped.txt").exists());
}

fn move_patch(from: &str, to: &str) -> String {
    [
        "*** Begin Patch",
        &format!("*** Update File: {from}"),
        &format!("*** Move to: {to}"),
        "@@",
        "-alpha",
        "+ALPHA",
        "*** End Patch",
    ]
    .join("\n")
}

/// Windows opens `.GIT` and `.git` as one folder, so the guard compares
/// names the same way, on a rename and on a new file alike.
#[test]
fn a_move_or_add_into_dot_git_in_any_letter_case_is_refused() {
    for dest in [".GIT/hooks/pre-commit", ".Git/x", ".git./x", ".git/hooks/x"] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join("notes.sh"), "alpha").unwrap();
        let out = apply_patch::call(
            dir.path(),
            &json!({ "patch": move_patch("notes.sh", dest) }),
        );
        assert!(
            matches!(out, ToolOutcome::Denied(_)),
            "{dest} moved: {out:?}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("notes.sh")).unwrap(),
            "alpha"
        );
        assert!(
            !dir.path().join(".git/hooks").exists(),
            "{dest} wrote into .git"
        );

        let add = format!("*** Begin Patch\n*** Add File: {dest}\n+echo hi\n*** End Patch");
        let out = apply_patch::call(dir.path(), &json!({ "patch": add }));
        assert!(
            matches!(out, ToolOutcome::Denied(_)),
            "{dest} added: {out:?}"
        );
        assert!(
            !dir.path().join(".git/hooks").exists(),
            "{dest} wrote into .git"
        );
    }
}

/// A deleted file's lines come back in the result, so a client can show the
/// deletion's `-N`, as Codex's diff card counts it.
#[test]
fn a_delete_reports_the_lines_the_file_held() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("stale.txt"), "one\ntwo\nthree\n").unwrap();
    let patch = "*** Begin Patch\n*** Delete File: stale.txt\n*** End Patch";
    let ToolOutcome::Ok(out) = apply_patch::call(dir.path(), &json!({ "patch": patch })) else {
        panic!("delete refused");
    };
    assert_eq!(out["deleted"], json!([{"path": "stale.txt", "lines": 3}]));
    assert!(!dir.path().join("stale.txt").exists());
}

/// A rename onto an existing file overwrites it, as Codex's does.
#[test]
fn a_move_onto_an_existing_file_replaces_it() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "alpha").unwrap();
    std::fs::write(dir.path().join("b.txt"), "old b").unwrap();
    let out = apply_patch::call(
        dir.path(),
        &json!({ "patch": move_patch("a.txt", "b.txt") }),
    );
    assert!(matches!(out, ToolOutcome::Ok(_)), "{out:?}");
    assert!(!dir.path().join("a.txt").exists());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
        "ALPHA"
    );
}

/// A rename that only changes the letter case really renames, on a
/// case-insensitive disk as on any other.
#[test]
fn a_case_only_rename_changes_the_name_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("readme.md"), "alpha").unwrap();
    let out = apply_patch::call(
        dir.path(),
        &json!({ "patch": move_patch("readme.md", "README.md") }),
    );
    assert!(matches!(out, ToolOutcome::Ok(_)), "{out:?}");
    let names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["README.md".to_string()]);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("README.md")).unwrap(),
        "ALPHA"
    );
}

/// A deny rule on a rename's destination refuses the whole patch through
/// the governed tool set, and nothing is touched.
#[test]
fn a_deny_rule_on_the_move_destination_refuses_the_patch() {
    use omnix::conventions::Governed;
    use omnix::conventions::hooks::{HooksConfig, Runner};
    use omnix::conventions::permissions::Rules;
    use omnix::conventions::settings::PermissionsSettings;
    use omnix::model::ToolHandler;
    use omnix::tools::LocalTools;

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("ok.txt"), "alpha").unwrap();
    let rules = Rules::from_settings(&PermissionsSettings {
        default_mode: Some("acceptEdits".to_string()),
        allow: vec![],
        ask: vec![],
        deny: vec!["Edit(secrets/**)".to_string()],
        additional_directories: vec![],
        ..Default::default()
    });
    let hooks = Runner::new(HooksConfig::new(), dir.path(), "test-session");
    let governed = Governed::new(LocalTools::new(dir.path()), rules, hooks, dir.path());
    let out = governed.call(
        "apply_patch",
        &json!({ "patch": move_patch("ok.txt", "secrets/x.txt") }),
    );
    assert!(matches!(out, ToolOutcome::Denied(_)), "{out:?}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("ok.txt")).unwrap(),
        "alpha"
    );
    assert!(!dir.path().join("secrets").exists());

    // The same patch to a path no rule names still goes through.
    let out = governed.call(
        "apply_patch",
        &json!({ "patch": move_patch("ok.txt", "docs/x.txt") }),
    );
    assert!(matches!(out, ToolOutcome::Ok(_)), "{out:?}");
}

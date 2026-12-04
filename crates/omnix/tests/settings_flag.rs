//! What reads the `--settings` file when it is gone
//! or broken (`conventions::settings::set_flag_file`, process wide, so this
//! file is its own test binary and its tests take `ONE` in turn): the
//! sandbox fails closed, and the claude CLI is still handed the path, which
//! it refuses at start, so that route fails the turn rather than run with
//! no rules.

use std::sync::Mutex;

use omnix::conventions::settings::set_flag_file;
use omnix::tools::sandbox::{Floor, Mode, flag_ticket, remember_flag, resolve};

/// The flag file is one per process: one test at a time sets it.
static ONE: Mutex<()> = Mutex::new(());

/// A flag file naming `denyRead` and no mode reads `workspace-write`; once a
/// cleaner deletes it, and again once it holds bad JSON, the mode reads
/// `read-only` and the `denyRead` it named is kept, so neither widens.
#[test]
fn a_gone_or_broken_settings_file_never_widens_the_sandbox() {
    let _one = ONE.lock().unwrap_or_else(|p| p.into_inner());
    let cwd = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let flag = dir.path().join("policy.json");
    std::fs::write(&flag, r#"{"sandbox": {"denyRead": ["~/.ssh"]}}"#).unwrap();
    set_flag_file(flag.clone()).unwrap();
    let ssh = home.path().join(".ssh");

    let first = resolve(cwd.path(), home.path());
    assert_eq!(first.mode, Mode::WorkspaceWrite);
    assert_eq!(first.deny_read, vec![ssh.clone()]);

    std::fs::remove_file(&flag).unwrap();
    let gone = resolve(cwd.path(), home.path());
    assert_eq!(gone.mode, Mode::ReadOnly, "a deleted file widened nothing");
    assert_eq!(gone.deny_read, vec![ssh.clone()], "its denyRead is kept");

    std::fs::write(&flag, "{ not json").unwrap();
    let broken = resolve(cwd.path(), home.path());
    assert_eq!(broken.mode, Mode::ReadOnly);
    assert_eq!(broken.deny_read, vec![ssh]);
}

/// The claude CLI is handed the `--settings` path even once the file is
/// gone: the CLI refuses a missing file at start ("Settings file not
/// found", claude.exe 2.1.288), so the turn on that route fails as the
/// CLI's error, never running without the file's rules.
#[cfg(unix)]
#[test]
fn a_gone_settings_file_still_reaches_the_claude_cli() {
    use omnix::model::{Block, Message, Request, Role};
    use omnix::providers::Provider;
    use omnix::providers::claude_code::ClaudeCodeProvider;
    use std::os::unix::fs::PermissionsExt;
    let _one = ONE.lock().unwrap_or_else(|p| p.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let args = dir.path().join("args.txt");
    let claude = dir.path().join("fake_claude.sh");
    std::fs::write(
        &claude,
        format!(
            "#!/bin/sh\n[ -n \"$DRY_RUN\" ] && exit 0\nprintf '%s\\n' \"$@\" > '{}'\necho '{}'\n",
            args.display(),
            r#"{"type":"result","subtype":"success","is_error":false,"result":"ok","session_id":"s","usage":{"input_tokens":1,"output_tokens":1}}"#,
        ),
    )
    .unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..250 {
        match std::process::Command::new(&claude)
            .env("DRY_RUN", "1")
            .status()
        {
            Err(e) if e.raw_os_error() == Some(26) => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            _ => break,
        }
    }
    let flag = dir.path().join("policy.json");
    std::fs::write(&flag, "{}").unwrap();
    set_flag_file(flag.clone()).unwrap();
    std::fs::remove_file(&flag).unwrap();
    let provider = ClaudeCodeProvider::new(claude.display().to_string(), dir.path().to_path_buf());
    let req = Request {
        messages: vec![Message {
            role: Role::User,
            content: vec![Block::Text { text: "hi".into() }],
        }],
        ..Default::default()
    };
    let _ = provider.complete(&req);
    let sent: Vec<String> = std::fs::read_to_string(&args)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let at = sent
        .iter()
        .position(|l| l == "--settings")
        .unwrap_or_else(|| panic!("{sent:?}"));
    assert_eq!(sent[at + 1], flag.display().to_string());
}

/// The `--settings` file's `disableAllHooks` turns the
/// user's hooks off but never the managed files', as the user's own does.
#[test]
fn a_settings_file_disable_all_hooks_keeps_the_managed_hooks() {
    let _one = ONE.lock().unwrap_or_else(|p| p.into_inner());
    let cwd = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let hook = r#"{"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "x"}]}]}}"#;
    std::fs::create_dir_all(home.path().join(".claude")).unwrap();
    std::fs::write(home.path().join(".claude").join("settings.json"), hook).unwrap();
    let managed = dir.path().join("managed-settings.json");
    std::fs::write(&managed, hook).unwrap();
    let flag = dir.path().join("off.json");
    std::fs::write(&flag, r#"{"disableAllHooks": true}"#).unwrap();
    set_flag_file(flag).unwrap();
    let loaded = omnix::conventions::settings::load_with_managed(cwd.path(), home.path(), &managed);
    assert!(loaded.disable_all_hooks);
    let scopes: Vec<&str> = loaded.hook_levels.iter().map(|l| l.scope).collect();
    assert_eq!(scopes, ["managed"]);
}

/// Setting the file reads it, so one deleted before
/// any sandbox read still keeps the `denyRead` it named, never a stale one
/// or none.
#[test]
fn a_settings_file_gone_before_any_read_keeps_its_deny_read() {
    let _one = ONE.lock().unwrap_or_else(|p| p.into_inner());
    let cwd = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let flag = dir.path().join("policy.json");
    std::fs::write(&flag, r#"{"sandbox": {"denyRead": ["~/.secret"]}}"#).unwrap();
    set_flag_file(flag.clone()).unwrap();
    std::fs::remove_file(&flag).unwrap();
    let gone = resolve(cwd.path(), home.path());
    assert_eq!(gone.mode, Mode::ReadOnly);
    assert_eq!(gone.deny_read, vec![home.path().join(".secret")]);
}

/// A file that does not parse, or is not there, is
/// refused when it is set, as the command's start refuses it.
#[test]
fn a_settings_file_that_does_not_parse_is_refused_when_set() {
    let _one = ONE.lock().unwrap_or_else(|p| p.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("bad.json");
    std::fs::write(&bad, "{ not json").unwrap();
    let err = set_flag_file(bad).unwrap_err();
    assert!(err.contains("does not parse"), "{err}");
    let err = set_flag_file(dir.path().join("none.json")).unwrap_err();
    assert!(err.contains("no such file"), "{err}");
}

/// The `read-only` a gone file reads lasts only
/// while it is gone. It is never held as the session's narrowest mode, so
/// an editor's delete then write save leaves the session as it was.
#[test]
fn a_gone_settings_files_read_only_is_not_held_by_the_floor() {
    let _one = ONE.lock().unwrap_or_else(|p| p.into_inner());
    let cwd = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let flag = dir.path().join("policy.json");
    std::fs::write(&flag, "{}").unwrap();
    set_flag_file(flag.clone()).unwrap();
    let mut floor = Floor::default();
    let read = |floor: &mut Floor| floor.apply_settings(&resolve(cwd.path(), home.path()));
    assert_eq!(read(&mut floor), Mode::WorkspaceWrite);
    std::fs::remove_file(&flag).unwrap();
    assert_eq!(read(&mut floor), Mode::ReadOnly);
    std::fs::write(&flag, "{}").unwrap();
    assert_eq!(
        read(&mut floor),
        Mode::WorkspaceWrite,
        "the save left it read-only"
    );
}

/// The start check and the sandbox use the loader's
/// own check, so a file the loader refuses (a top level or `permissions`
/// that is not an object) is refused at start and read as gone later.
#[test]
fn a_settings_file_the_loader_refuses_is_refused_at_start_and_by_the_sandbox() {
    let _one = ONE.lock().unwrap_or_else(|p| p.into_inner());
    let cwd = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let flag = dir.path().join("policy.json");
    for refused in ["[]", r#"{"permissions": ["Bash"]}"#] {
        std::fs::write(&flag, refused).unwrap();
        assert!(
            set_flag_file(flag.clone()).is_err(),
            "{refused} passed the start check"
        );
    }
    std::fs::write(&flag, r#"{"sandbox": {"denyRead": ["~/.keys"]}}"#).unwrap();
    set_flag_file(flag.clone()).unwrap();
    std::fs::write(
        &flag,
        r#"{"permissions": ["Bash"], "sandbox": {"mode": "unconfined"}}"#,
    )
    .unwrap();
    let read = resolve(cwd.path(), home.path());
    assert_eq!(read.mode, Mode::ReadOnly, "a refused file read as parsed");
    assert_eq!(read.deny_read, vec![home.path().join(".keys")]);
}

/// The file's last parse is ordered by the ticket
/// each read took before reading, so a slow read of an older file landing
/// after a newer one never puts its `denyRead` back.
#[test]
fn a_late_read_of_an_older_file_never_replaces_a_newer_parse() {
    let _one = ONE.lock().unwrap_or_else(|p| p.into_inner());
    let cwd = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let flag = dir.path().join("policy.json");
    std::fs::write(&flag, "{}").unwrap();
    set_flag_file(flag.clone()).unwrap();
    let older = flag_ticket();
    let newer = flag_ticket();
    let deny = |entry: &str| serde_json::json!({"sandbox": {"denyRead": [entry]}});
    remember_flag(deny("~/.newer"), newer);
    remember_flag(deny("~/.older"), older);
    std::fs::remove_file(&flag).unwrap();
    let gone = resolve(cwd.path(), home.path());
    assert_eq!(gone.deny_read, vec![home.path().join(".newer")]);
}

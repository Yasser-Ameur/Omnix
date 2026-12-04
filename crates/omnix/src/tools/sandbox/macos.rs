//! The macOS backend: the command runs under
//! `/usr/bin/sandbox-exec -p <profile>`, a Seatbelt profile generated from
//! the policy in the shape Claude Code and Codex use: every write denied
//! but to the writable folders and the terminal devices, the protected
//! folders denied after them (a later rule wins), each hidden path denied
//! reads, and under `read-only` every outbound IP connection denied. The
//! rest stays allowed, so a command may still ask a system service (a
//! launchd job, LaunchServices' `open`) to act outside the profile: the
//! mode reads `partial` and says so. No run of this backend has happened
//! on a Mac yet. An escalated call keeps
//! its session's outbound deny and hidden reads, and an `unconfined` one
//! from a confined session runs under a profile allowing every write
//! (`sandbox::command_within`).

use std::path::{Path, PathBuf};
use std::process::Command;

use super::{Enforcement, Mode, Policy, Refusal, Status, find_program};

const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// What `partial` leaves open here.
pub const PARTIAL_REASON: &str = "the profile denies writes, hidden reads and (under read-only) outbound IP connections, and allows everything else, so a command can still ask a system service such as launchd or open to act outside it, and Unix sockets stay reachable";

pub fn status(policy: &Policy) -> Status {
    if !Path::new(SANDBOX_EXEC).exists() {
        return Status::new(
            policy.mode,
            Enforcement::Unavailable,
            Some(format!("{SANDBOX_EXEC} is not on this Mac")),
        );
    }
    Status::new(
        policy.mode,
        Enforcement::Partial,
        Some(PARTIAL_REASON.into()),
    )
}

/// The path Seatbelt matches: the real one (`/tmp` is `/private/tmp`), or
/// for a path not made yet its real parent and its own name.
fn real(path: &Path) -> PathBuf {
    if let Ok(p) = path.canonicalize() {
        return p;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => real(parent).join(name),
        _ => path.to_path_buf(),
    }
}

/// `path` as a profile string literal.
fn quoted(path: &Path) -> String {
    let text = path.to_string_lossy();
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The Seatbelt profile for `policy`, its session running `session`.
pub fn profile(policy: &Policy, session: Mode) -> String {
    let mut out = vec!["(version 1)".to_string(), "(allow default)".to_string()];
    if policy.mode != Mode::Unconfined {
        out.push("(deny file-write*)".into());
    }
    let mut writable: Vec<String> = policy
        .writable()
        .iter()
        .map(|w| format!("(subpath {})", quoted(&real(w))))
        .collect();
    writable.extend(
        ["/dev/null", "/dev/zero", "/dev/tty", "/dev/dtracehelper"]
            .iter()
            .map(|d| format!("(literal \"{d}\")")),
    );
    writable.push("(regex #\"^/dev/ttys[0-9]+$\")".into());
    out.push(format!("(allow file-write* {})", writable.join(" ")));
    let protected: Vec<String> = policy
        .protected()
        .iter()
        .map(|p| format!("(subpath {})", quoted(&real(p))))
        .collect();
    if !protected.is_empty() {
        out.push(format!("(deny file-write* {})", protected.join(" ")));
        // The temp folder inside a protected Omnix home stays writable.
        out.push(format!(
            "(allow file-write* (subpath {}))",
            quoted(&real(&policy.temp))
        ));
    }
    let hidden: Vec<String> = policy
        .hidden_now()
        .iter()
        .map(|h| {
            if h.is_dir() {
                format!("(subpath {})", quoted(h))
            } else {
                format!("(literal {})", quoted(h))
            }
        })
        .collect();
    if !hidden.is_empty() {
        out.push(format!("(deny file-read* {})", hidden.join(" ")));
    }
    if policy.mode == Mode::ReadOnly || session == Mode::ReadOnly {
        out.push("(deny network-outbound (remote ip))".into());
    }
    out.join("\n")
}

/// The command for `program args` under `policy`, its session running
/// `session`.
pub fn command(
    policy: &Policy,
    session: Mode,
    program: &str,
    args: &[String],
) -> Result<Command, Refusal> {
    let path = std::env::var_os("PATH");
    let found = find_program(program, path.as_deref(), &[]).ok_or(Refusal::NotFound)?;
    let mut cmd = crate::process::command(SANDBOX_EXEC);
    cmd.arg("-p")
        .arg(profile(policy, session))
        .arg("--")
        .arg(found)
        .args(args);
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(mode: Mode, root: &Path, home: &Path) -> Policy {
        Policy {
            mode,
            root: root.to_path_buf(),
            temp: home.join("runs").join("s1").join("tmp"),
            deny_read: Vec::new(),
            hidden: Vec::new(),
            omnix_home: Some(home.to_path_buf()),
        }
    }

    #[test]
    fn the_profile_denies_protected_folders_after_granting_the_workspace() {
        let (root, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let p = policy(Mode::WorkspaceWrite, root.path(), home.path());
        let text = profile(&p, p.mode);
        let grant = text.find("(allow file-write* (subpath").unwrap();
        let deny = text.find(".git").unwrap();
        assert!(grant < deny, "{text}");
        assert!(!text.contains("network-outbound"));
        let ro = profile(&p.with_mode(Mode::ReadOnly), Mode::ReadOnly);
        assert!(ro.contains("(deny network-outbound (remote ip))"));
        // An escalated call keeps the outbound deny, and
        // an `unconfined` one writes everywhere.
        let ws = profile(&p, Mode::ReadOnly);
        assert!(ws.contains("(deny network-outbound (remote ip))"));
        let wide = profile(&p.with_mode(Mode::Unconfined), Mode::ReadOnly);
        assert!(!wide.contains("(deny file-write*)"), "{wide}");
        assert!(wide.contains("(deny network-outbound (remote ip))"));
    }

    #[test]
    fn a_confined_command_writes_the_workspace_and_nothing_outside() {
        let (root, home, outside) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        let p = policy(Mode::WorkspaceWrite, root.path(), home.path());
        p.prepare_dirs().unwrap();
        let sh = |script: &str| {
            command(&p, p.mode, "sh", &["-c".into(), script.into()])
                .unwrap()
                .current_dir(root.path())
                .status()
                .unwrap()
                .success()
        };
        assert!(sh("echo hi > inside"));
        let target = outside.path().join("escaped");
        assert!(!sh(&format!("echo hi > '{}'", target.display())));
        assert!(!target.exists());
        assert!(!sh("echo hi > .claude/settings.json"));
    }
}

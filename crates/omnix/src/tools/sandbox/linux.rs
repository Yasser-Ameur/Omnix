//! The Linux backend: `bwrap` when it is on `PATH` outside
//! the session's folder and runs here (probed once), else Landlock and
//! seccomp applied by the child itself through raw syscalls between fork
//! and exec, the Landlock ABI probed once.
//!
//! Landlock only adds access: a ruleset handles every filesystem right
//! this kernel knows, grants read and execute everywhere a command may
//! read, and every right on the writable folders. A hidden path (a
//! `denyRead` entry, the server's token files) is left out by granting
//! reads around it: each folder on its way is listable, every other entry
//! in it readable, the path itself not. A grant covers a folder and all
//! under it, so the protected folders inside a writable session folder
//! stay writable to a command (`workspace-write` reads `partial`); bwrap
//! binds them read only instead (`full`). Under `read-only` a seccomp
//! filter refuses a socket of any family but `AF_UNIX` and `io_uring`, so
//! no outbound connection opens; bwrap unshares the network instead.
//!
//! An escalated call (`sandbox::command_within`) keeps
//! its session's refusals: the network stays refused when the session runs
//! `read-only`, and an `unconfined` call from a confined session runs here
//! with every path writable (bwrap `--bind / /`, Landlock every right on
//! `/`) and the hidden paths still hidden.

use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use super::{Enforcement, Mode, Policy, Refusal, Status, find_program, is_within};

const CREATE_RULESET_VERSION: u32 = 1;
const RULE_PATH_BENEATH: libc::c_int = 1;

const EXECUTE: u64 = 1 << 0;
const WRITE_FILE: u64 = 1 << 1;
const READ_FILE: u64 = 1 << 2;
const READ_DIR: u64 = 1 << 3;
const REMOVE_DIR: u64 = 1 << 4;
const REMOVE_FILE: u64 = 1 << 5;
const MAKE_CHAR: u64 = 1 << 6;
const MAKE_DIR: u64 = 1 << 7;
const MAKE_REG: u64 = 1 << 8;
const MAKE_SOCK: u64 = 1 << 9;
const MAKE_FIFO: u64 = 1 << 10;
const MAKE_BLOCK: u64 = 1 << 11;
const MAKE_SYM: u64 = 1 << 12;
const REFER: u64 = 1 << 13;
const TRUNCATE: u64 = 1 << 14;

const READ: u64 = EXECUTE | READ_FILE | READ_DIR;
/// The rights a rule on a file (not a folder) may carry.
const FILE_RIGHTS: u64 = EXECUTE | WRITE_FILE | READ_FILE | TRUNCATE;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

/// The filesystem rights Landlock ABI `abi` handles.
fn handled(abi: u32) -> u64 {
    let mut rights = EXECUTE
        | WRITE_FILE
        | READ_FILE
        | READ_DIR
        | REMOVE_DIR
        | REMOVE_FILE
        | MAKE_CHAR
        | MAKE_DIR
        | MAKE_REG
        | MAKE_SOCK
        | MAKE_FIFO
        | MAKE_BLOCK
        | MAKE_SYM;
    if abi >= 2 {
        rights |= REFER;
    }
    if abi >= 3 {
        rights |= TRUNCATE;
    }
    rights
}

/// The Landlock ABI this kernel speaks, or why there is none.
pub fn landlock_abi() -> Result<u32, String> {
    // SAFETY: the version query reads no memory (null attr, size 0).
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            CREATE_RULESET_VERSION,
        )
    };
    if abi >= 1 {
        return u32::try_from(abi).map_err(|e| e.to_string());
    }
    let err = std::io::Error::last_os_error();
    Err(match err.raw_os_error() {
        Some(libc::ENOSYS) => "this kernel has no Landlock (ENOSYS)".to_string(),
        Some(libc::EOPNOTSUPP) => {
            "Landlock is built into this kernel but not enabled (EOPNOTSUPP; add it to the lsm= boot list)"
                .to_string()
        }
        _ => format!("Landlock could not be probed: {err}"),
    })
}

struct Probe {
    bwrap: Option<PathBuf>,
    landlock: Result<u32, String>,
}

/// Probed once per process: a `bwrap` on `PATH` that runs a command here
/// (a container without user namespaces cannot), and Landlock's ABI.
fn probe() -> &'static Probe {
    static PROBE: OnceLock<Probe> = OnceLock::new();
    PROBE.get_or_init(|| {
        let bwrap = find_program("bwrap", std::env::var_os("PATH").as_deref(), &[]).filter(|b| {
            crate::process::command(b)
                .args([
                    "--ro-bind",
                    "/",
                    "/",
                    "--dev",
                    "/dev",
                    "--unshare-net",
                    "--",
                    "true",
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        });
        Probe {
            bwrap,
            landlock: landlock_abi(),
        }
    })
}

/// The bwrap this policy may use: never one inside the session's folder,
/// which a command there could have put on `PATH` itself.
fn bwrap_for(policy: &Policy) -> Option<&'static Path> {
    probe()
        .bwrap
        .as_deref()
        .filter(|b| !is_within(&policy.root, b))
}

/// The backend that runs a command under `policy` here, named with what
/// the probe found, for a test's assertion message.
#[cfg(test)]
pub(crate) fn backend(policy: &Policy) -> String {
    let p = probe();
    let name = if bwrap_for(policy).is_some() {
        "bubblewrap"
    } else {
        "Landlock plus seccomp"
    };
    format!(
        "{name} (probe: bwrap {:?}, Landlock ABI {:?})",
        p.bwrap, p.landlock
    )
}

/// A Python line that opens an inet socket and connects it out.
#[cfg(test)]
pub(crate) const CONNECT_OUT: &str = "import socket; s = socket.socket(socket.AF_INET, socket.SOCK_STREAM); s.settimeout(3); s.connect(('1.1.1.1', 53))";

/// Panics unless [`CONNECT_OUT`] under `policy` failed the way its backend
/// refuses it: bwrap's empty network namespace has no route, so the socket
/// opens and the connect fails; Landlock's seccomp filter refuses the socket
/// itself. `shown` is the command's status, stdout and stderr.
#[cfg(test)]
pub(crate) fn assert_no_connection(
    policy: &Policy,
    what: &str,
    failed: bool,
    stderr: &str,
    shown: &str,
) {
    let expected = if bwrap_for(policy).is_some() {
        "Network is unreachable"
    } else {
        "Operation not permitted"
    };
    assert!(
        failed && stderr.contains(expected),
        "{what} under {}: expected a failure saying `{expected}`; {shown}",
        backend(policy)
    );
}

/// Whether the network filter exists for this architecture.
const HAS_NET_FILTER: bool = cfg!(any(target_arch = "x86_64", target_arch = "aarch64"));

/// What `read-only` leaves open even when it is `full`: the network
/// refusal covers inet sockets only (a bwrap profile unshares the network
/// namespace, which leaves the same Unix sockets reachable on disk).
pub const UNIX_SOCKETS: &str = "refuses inet sockets; Unix sockets stay reachable, so a command can still talk to a local daemon listening on one";

/// What a policy's mode is enforced as, given what the probe found.
pub fn status_from(
    mode: Mode,
    bwrap: bool,
    landlock: &Result<u32, String>,
    net_filter: bool,
) -> Status {
    if mode == Mode::Unconfined {
        return Status::new(mode, Enforcement::None, None);
    }
    let unix_note = (mode == Mode::ReadOnly).then(|| UNIX_SOCKETS.to_string());
    if bwrap {
        return Status::new(mode, Enforcement::Full, unix_note);
    }
    let abi = match landlock {
        Ok(abi) => *abi,
        Err(why) => {
            return Status::new(
                mode,
                Enforcement::Unavailable,
                Some(format!(
                    "{why}, and no bwrap on PATH runs here, so a confined command cannot be run"
                )),
            );
        }
    };
    let mut open = Vec::new();
    if mode == Mode::WorkspaceWrite {
        open.push(
            "Landlock grants the session's folder with everything under it, so a command can still write .git, .claude and the other protected folders there, and a .claude it writes (settings, hooks) or a .git hook can widen later runs (apply_patch refuses them; bwrap on PATH would keep them read only)"
                .to_string(),
        );
    }
    if abi < 3 {
        open.push(format!(
            "Landlock ABI {abi} on this kernel cannot confine truncate (ABI 3 can)"
        ));
    }
    if mode == Mode::ReadOnly && !net_filter {
        open.push("outbound network is not refused on this architecture".to_string());
    }
    if open.is_empty() {
        Status::new(mode, Enforcement::Full, unix_note)
    } else {
        open.extend(unix_note);
        Status::new(mode, Enforcement::Partial, Some(open.join("; ")))
    }
}

pub fn status(policy: &Policy) -> Status {
    let p = probe();
    status_from(
        policy.mode,
        bwrap_for(policy).is_some(),
        &p.landlock,
        HAS_NET_FILTER,
    )
}

/// Landlock's ruleset, held open until the command is spawned.
pub struct Guard(#[allow(dead_code)] OwnedFd);

/// Whether a call under `policy` from a session running `session` opens
/// no inet socket: the call's own mode or its session's is `read-only`.
fn refuses_network(policy: &Policy, session: Mode) -> bool {
    policy.mode == Mode::ReadOnly || session == Mode::ReadOnly
}

/// The folders a call may write: every path for an `unconfined` call kept
/// confined, else the policy's own.
fn writable(policy: &Policy) -> Vec<PathBuf> {
    if policy.mode == Mode::Unconfined {
        vec![PathBuf::from("/")]
    } else {
        policy.writable()
    }
}

/// The command for `program args` under `policy`, its session running
/// `session` (the policy's own mode unless the call escalated).
pub fn command(
    policy: &Policy,
    session: Mode,
    program: &str,
    args: &[String],
) -> Result<(Command, Option<Guard>), Refusal> {
    if let Some(bwrap) = bwrap_for(policy) {
        let path = std::env::var_os("PATH");
        let found = find_program(program, path.as_deref(), &[]).ok_or(Refusal::NotFound)?;
        let mut cmd = crate::process::command(bwrap);
        cmd.args(bwrap_args(policy, session, &found, args));
        return Ok((cmd, None));
    }
    let abi = probe()
        .landlock
        .clone()
        .map_err(|why| Refusal::Refused(format!("{}: {why}", super::blocked(policy.mode))))?;
    let ruleset = ruleset(policy, abi).map_err(Refusal::RunnerFailed)?;
    let filter = refuses_network(policy, session)
        .then(net_filter)
        .flatten()
        .map(Arc::new);
    let fd = ruleset.as_raw_fd();
    let mut cmd = crate::process::command(program);
    cmd.args(args);
    // SAFETY: between fork and exec only raw syscalls run, on memory the
    // parent built before the fork (the filter) and an fd it holds open.
    unsafe {
        cmd.pre_exec(move || confine_self(fd, filter.as_deref().map(Vec::as_slice)));
    }
    Ok((cmd, Some(Guard(ruleset))))
}

/// Applies the seccomp filter (when given) and Landlock's ruleset `fd` to
/// the calling process. Only async signal safe calls: it runs between fork
/// and exec.
fn confine_self(fd: libc::c_int, filter: Option<&[libc::sock_filter]>) -> std::io::Result<()> {
    // SAFETY: plain syscalls on integers and on the filter the caller holds.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if let Some(filter) = filter {
            let prog = libc::sock_fprog {
                len: u16::try_from(filter.len()).unwrap_or(u16::MAX),
                filter: filter.as_ptr().cast_mut(),
            };
            if libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &raw const prog,
                0,
                0,
            ) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
        }
        if libc::syscall(libc::SYS_landlock_restrict_self, fd, 0u32) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// The ruleset for `policy` on Landlock ABI `abi`.
fn ruleset(policy: &Policy, abi: u32) -> Result<OwnedFd, String> {
    let handled = handled(abi);
    let attr = RulesetAttr {
        handled_access_fs: handled,
    };
    // SAFETY: `attr` lives across the call and its size is passed.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &raw const attr,
            size_of::<RulesetAttr>(),
            0u32,
        )
    };
    if fd < 0 {
        return Err(format!(
            "Landlock refused a ruleset: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: a fresh fd the kernel just returned, owned from here.
    let ruleset = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
    let rules = Rules {
        fd: ruleset.as_raw_fd(),
        handled,
    };
    let hidden = policy.hidden_now();
    if hidden.is_empty() {
        rules.add(Path::new("/"), READ)?;
    } else {
        rules.reads_around(Path::new("/"), &hidden)?;
    }
    for dir in writable(policy) {
        // A folder holding a hidden path gets no read right of its own: its
        // reads came from the walk above.
        let rights = if hidden.iter().any(|h| is_within(&dir, h)) {
            handled & !READ
        } else {
            handled
        };
        rules.add(&dir, rights)?;
    }
    for dev in [
        "/dev/null",
        "/dev/zero",
        "/dev/full",
        "/dev/tty",
        "/dev/random",
        "/dev/urandom",
    ] {
        let _ = rules.add(Path::new(dev), READ_FILE | WRITE_FILE);
    }
    let _ = rules.add(Path::new("/dev/pts"), READ | WRITE_FILE);
    Ok(ruleset)
}

struct Rules {
    fd: libc::c_int,
    handled: u64,
}

impl Rules {
    /// Grants `access` on `path` and everything under it; a path that is
    /// not there is skipped.
    fn add(&self, path: &Path, access: u64) -> Result<(), String> {
        let Ok(c) = CString::new(path.as_os_str().as_bytes()) else {
            return Ok(());
        };
        // SAFETY: a NUL terminated path; the fd is closed below.
        let raw = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if raw < 0 {
            return Ok(());
        }
        // SAFETY: a fresh fd, owned from here.
        let file = unsafe { OwnedFd::from_raw_fd(raw) };
        let is_dir = std::fs::metadata(path).is_ok_and(|m| m.is_dir());
        let mut allowed = access & self.handled;
        if !is_dir {
            allowed &= FILE_RIGHTS;
        }
        if allowed == 0 {
            return Ok(());
        }
        let attr = PathBeneathAttr {
            allowed_access: allowed,
            parent_fd: file.as_raw_fd(),
        };
        // SAFETY: `attr` lives across the call.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                self.fd,
                RULE_PATH_BENEATH,
                &raw const attr,
                0u32,
            )
        };
        if rc != 0 {
            return Err(format!(
                "Landlock refused a rule for {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    /// Grants reads on everything under `dir` but the `hidden` paths: `dir`
    /// itself listable, each entry readable unless it is hidden, lies in a
    /// hidden folder, or leads to one (walked into instead, a link to one
    /// skipped).
    fn reads_around(&self, dir: &Path, hidden: &[PathBuf]) -> Result<(), String> {
        self.add(dir, READ_DIR)?;
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Ok(());
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(real) = path.canonicalize() else {
                continue;
            };
            if hidden.iter().any(|h| real.starts_with(h)) {
                continue;
            }
            if hidden.iter().any(|h| h.starts_with(&real)) {
                let link = entry.file_type().is_ok_and(|t| t.is_symlink());
                if !link {
                    self.reads_around(&path, hidden)?;
                }
                continue;
            }
            self.add(&path, READ)?;
        }
        Ok(())
    }
}

const AUDIT_ARCH: u32 = if cfg!(target_arch = "aarch64") {
    0xC000_00B7
} else {
    0xC000_003E
};

enum To {
    Next,
    Deny,
    Allow,
}

/// The seccomp filter for `read-only`: a socket of any family but
/// `AF_UNIX`, and `io_uring` (which opens sockets of its own), fail with
/// `EPERM`; on x86_64 an x32 call does too. A call from another
/// architecture fails whole. `None` where no filter is written.
fn net_filter() -> Option<Vec<libc::sock_filter>> {
    if !HAS_NET_FILTER {
        return None;
    }
    const LD_ABS: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
    const JEQ: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
    const JGE: u16 = 0x35; // BPF_JMP | BPF_JGE | BPF_K
    const RET: u16 = 0x06; // BPF_RET | BPF_K
    let socket = u32::try_from(libc::SYS_socket).ok()?;
    let uring = u32::try_from(libc::SYS_io_uring_setup).ok()?;
    let unix = u32::try_from(libc::AF_UNIX).ok()?;
    let mut prog: Vec<(u16, u32, To, To)> = vec![
        (LD_ABS, 4, To::Next, To::Next),
        (JEQ, AUDIT_ARCH, To::Next, To::Deny),
        (LD_ABS, 0, To::Next, To::Next),
    ];
    if cfg!(target_arch = "x86_64") {
        prog.push((JGE, 0x4000_0000, To::Deny, To::Next));
    }
    prog.extend([
        (JEQ, uring, To::Deny, To::Next),
        (JEQ, socket, To::Next, To::Allow),
        (LD_ABS, 16, To::Next, To::Next),
        (JEQ, unix, To::Allow, To::Deny),
    ]);
    let deny = prog.len();
    let allow = deny + 1;
    let offset = |at: usize, to: &To| -> u8 {
        let target = match to {
            To::Next => at + 1,
            To::Deny => deny,
            To::Allow => allow,
        };
        u8::try_from(target - at - 1).unwrap_or(0)
    };
    let mut out: Vec<libc::sock_filter> = prog
        .iter()
        .enumerate()
        .map(|(at, (code, k, jt, jf))| libc::sock_filter {
            code: *code,
            jt: offset(at, jt),
            jf: offset(at, jf),
            k: *k,
        })
        .collect();
    let errno = u32::try_from(libc::EPERM).ok()?;
    out.push(libc::sock_filter {
        code: RET,
        jt: 0,
        jf: 0,
        k: 0x0005_0000 | errno,
    });
    out.push(libc::sock_filter {
        code: RET,
        jt: 0,
        jf: 0,
        k: 0x7fff_0000,
    });
    Some(out)
}

/// bwrap's arguments for `program args` under `policy`, its session running
/// `session`: the whole tree read only (writable for an `unconfined` call
/// kept confined), a fresh `/dev`, the writable folders bound writable,
/// the protected ones read only over them, the temp folder writable again
/// (it may lie in a protected Omnix home), each hidden folder an empty
/// tmpfs and each hidden file `/dev/null`, the network unshared when the
/// call or its session is `read-only`.
pub fn bwrap_args(policy: &Policy, session: Mode, program: &Path, args: &[String]) -> Vec<String> {
    let s = |p: &Path| p.display().to_string();
    let root = if policy.mode == Mode::Unconfined {
        "--bind"
    } else {
        "--ro-bind"
    };
    let mut out: Vec<String> = ["--die-with-parent", root, "/", "/", "--dev", "/dev"]
        .map(String::from)
        .to_vec();
    if policy.mode == Mode::WorkspaceWrite {
        out.extend(["--bind".into(), s(&policy.root), s(&policy.root)]);
        for p in policy.protected().iter().filter(|p| p.exists()) {
            out.extend(["--ro-bind".into(), s(p), s(p)]);
        }
    }
    out.extend(["--bind".into(), s(&policy.temp), s(&policy.temp)]);
    for h in policy.hidden_now() {
        if h.is_dir() {
            out.extend(["--tmpfs".into(), s(&h)]);
        } else {
            out.extend(["--ro-bind".into(), "/dev/null".into(), s(&h)]);
        }
    }
    if refuses_network(policy, session) {
        out.push("--unshare-net".into());
    }
    out.extend(["--chdir".into(), s(&policy.root), "--".into(), s(program)]);
    out.extend(args.iter().cloned());
    out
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

    /// Landlock where this kernel has it; the test that needs it says so
    /// and passes when it does not, since the kernel the tests run on
    /// decides, not the code.
    fn landlock() -> Option<u32> {
        match landlock_abi() {
            Ok(abi) => Some(abi),
            Err(why) => {
                eprintln!("skipped: {why}");
                None
            }
        }
    }

    fn sh(policy: &Policy, script: &str) -> std::process::Output {
        let argv = ["sh".to_string(), "-c".into(), script.into()];
        let (mut cmd, confined) = super::super::command(policy, &argv).expect("a command");
        cmd.current_dir(&policy.root);
        let out = cmd.output().expect("ran");
        drop(confined);
        out
    }

    #[test]
    fn an_old_kernel_reads_unavailable_with_its_reason() {
        let none = Err("this kernel has no Landlock (ENOSYS)".to_string());
        let s = status_from(Mode::ReadOnly, false, &none, true);
        assert_eq!(s.enforcement, Enforcement::Unavailable);
        assert!(s.reason.unwrap().contains("ENOSYS"));
        assert_eq!(
            status_from(Mode::ReadOnly, true, &none, true).enforcement,
            Enforcement::Full
        );
    }

    #[test]
    fn landlock_is_full_for_read_only_and_partial_for_workspace_write() {
        let ro = status_from(Mode::ReadOnly, false, &Ok(7), true);
        assert_eq!(ro.enforcement, Enforcement::Full);
        assert!(ro.reason.unwrap().contains("Unix sockets stay reachable"));
        let bwrap = status_from(Mode::ReadOnly, true, &Ok(7), true);
        assert!(
            bwrap
                .reason
                .unwrap()
                .contains("Unix sockets stay reachable")
        );
        let ws = status_from(Mode::WorkspaceWrite, false, &Ok(7), true);
        assert_eq!(ws.enforcement, Enforcement::Partial);
        let why = ws.reason.unwrap();
        assert!(why.contains("protected folders"));
        assert!(why.contains("widen later runs"), "{why}");
        let old = status_from(Mode::ReadOnly, false, &Ok(2), true);
        assert_eq!(old.enforcement, Enforcement::Partial);
        assert!(old.reason.unwrap().contains("truncate"));
        let no_net = status_from(Mode::ReadOnly, false, &Ok(7), false);
        assert!(no_net.reason.unwrap().contains("network"));
    }

    #[test]
    fn the_probe_reports_this_kernels_landlock() {
        let p = policy(Mode::ReadOnly, Path::new("/tmp"), Path::new("/tmp/h"));
        let s = status(&p);
        eprintln!(
            "landlock {:?}, bwrap {:?}: {:?}",
            probe().landlock,
            probe().bwrap,
            s
        );
        match &probe().landlock {
            Err(_) if probe().bwrap.is_none() => {
                assert_eq!(s.enforcement, Enforcement::Unavailable)
            }
            _ => assert_ne!(s.enforcement, Enforcement::Unavailable),
        }
    }

    #[test]
    fn read_only_writes_only_the_temp_folder() {
        if probe().bwrap.is_none() && landlock().is_none() {
            eprintln!("skipping: neither bwrap nor Landlock runs here");
            return;
        }
        let (root, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let p = policy(Mode::ReadOnly, root.path(), home.path());
        let out = sh(&p, "echo hi > \"$TMPDIR/ok\" && cat \"$TMPDIR/ok\"");
        assert!(out.status.success(), "{out:?}");
        assert!(p.temp.join("ok").is_file());
        let out = sh(&p, "echo hi > in-root");
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("ermission denied")
                || String::from_utf8_lossy(&out.stderr).contains("Read-only")
        );
        assert!(!root.path().join("in-root").exists());
    }

    #[test]
    fn workspace_write_writes_the_folder_but_nothing_outside_it() {
        if probe().bwrap.is_none() && landlock().is_none() {
            eprintln!("skipping: neither bwrap nor Landlock runs here");
            return;
        }
        let (root, home, outside) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        let p = policy(Mode::WorkspaceWrite, root.path(), home.path());
        let out = sh(&p, "mkdir sub && echo hi > sub/f && mv sub/f g && cat g");
        assert!(out.status.success(), "{out:?}");
        let target = outside.path().join("escaped");
        let out = sh(&p, &format!("echo hi > '{}'", target.display()));
        assert!(!out.status.success());
        assert!(!target.exists());
    }

    #[test]
    fn a_hidden_path_cannot_be_read_but_its_neighbours_can() {
        if probe().bwrap.is_none() && landlock().is_none() {
            eprintln!("skipping: neither bwrap nor Landlock runs here");
            return;
        }
        let (root, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(root.path().join(".env"), "SECRET=1").unwrap();
        std::fs::write(root.path().join("plain"), "open").unwrap();
        std::fs::create_dir(root.path().join("vault")).unwrap();
        std::fs::write(root.path().join("vault").join("key"), "k").unwrap();
        let mut p = policy(Mode::WorkspaceWrite, root.path(), home.path());
        p.deny_read = vec![root.path().join(".env"), root.path().join("vault")];
        let out = sh(&p, "cat plain");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "open", "{out:?}");
        assert!(!sh(&p, "cat .env").status.success());
        assert!(!sh(&p, "cat vault/key").status.success());
        assert!(
            sh(&p, "echo w > new && echo done").status.success(),
            "still writable"
        );
    }

    #[test]
    fn read_only_refuses_an_inet_socket_and_keeps_unix_ones() {
        let Some(filter) = net_filter() else {
            eprintln!("skipped: no network filter on this architecture");
            return;
        };
        // SAFETY: the child runs only raw syscalls and `_exit` after fork.
        unsafe {
            let pid = libc::fork();
            assert!(pid >= 0);
            if pid == 0 {
                let prog = libc::sock_fprog {
                    len: filter.len() as u16,
                    filter: filter.as_ptr().cast_mut(),
                };
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                    || libc::prctl(
                        libc::PR_SET_SECCOMP,
                        libc::SECCOMP_MODE_FILTER,
                        &raw const prog,
                        0,
                        0,
                    ) != 0
                {
                    libc::_exit(3);
                }
                let inet = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
                let inet6 = libc::socket(libc::AF_INET6, libc::SOCK_DGRAM, 0);
                let unix = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
                libc::_exit(if inet < 0 && inet6 < 0 && unix >= 0 {
                    0
                } else {
                    1
                });
            }
            let mut status = 0;
            libc::waitpid(pid, &mut status, 0);
            assert!(libc::WIFEXITED(status));
            let code = libc::WEXITSTATUS(status);
            if code == 3 {
                eprintln!("skipped: seccomp is not allowed here");
                return;
            }
            assert_eq!(code, 0, "an inet socket opened under the filter");
        }
    }

    #[test]
    fn a_read_only_command_cannot_connect_out() {
        if probe().bwrap.is_none() && landlock().is_none() {
            eprintln!("skipping: neither bwrap nor Landlock runs here");
            return;
        }
        if !Path::new("/usr/bin/python3").exists() {
            eprintln!("skipped: no python3 to open a socket with");
            return;
        }
        let (root, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let p = policy(Mode::ReadOnly, root.path(), home.path());
        let argv = ["python3".to_string(), "-c".into(), CONNECT_OUT.into()];
        let (mut cmd, _c) = super::super::command(&p, &argv).unwrap();
        let out = cmd.output().unwrap();
        assert_no_connection(
            &p,
            "read-only",
            !out.status.success(),
            &String::from_utf8_lossy(&out.stderr),
            &format!("{out:?}"),
        );
        // Opening a socket needs no route, so this holds on a runner with
        // no network too.
        let open = [
            "python3".to_string(),
            "-c".into(),
            "import socket; socket.socket(socket.AF_INET, socket.SOCK_STREAM)".into(),
        ];
        let ws = p.with_mode(Mode::WorkspaceWrite);
        let (mut cmd, _c) = super::super::command(&ws, &open).unwrap();
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "workspace-write under {} did not keep the network: {out:?}",
            backend(&ws)
        );
    }

    /// An escalated call widens writes only.
    #[test]
    fn bwrap_keeps_the_network_and_the_hidden_paths_of_an_escalated_call() {
        let (root, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let secret = root.path().join("secret");
        std::fs::write(&secret, "s").unwrap();
        let mut p = policy(Mode::ReadOnly, root.path(), home.path());
        p.hidden = vec![secret.clone()];
        let hide = format!(
            "--ro-bind /dev/null {}",
            secret.canonicalize().unwrap().display()
        );
        let args = |call: Mode, session: Mode| {
            bwrap_args(&p.with_mode(call), session, Path::new("/bin/ls"), &[]).join(" ")
        };
        let ws = args(Mode::WorkspaceWrite, Mode::ReadOnly);
        assert!(ws.contains("--unshare-net") && ws.contains(&hide), "{ws}");
        let wide = args(Mode::Unconfined, Mode::ReadOnly);
        assert!(
            wide.starts_with("--die-with-parent --bind / / --dev /dev"),
            "{wide}"
        );
        assert!(
            wide.contains("--unshare-net") && wide.contains(&hide),
            "{wide}"
        );
        let from_ws = args(Mode::Unconfined, Mode::WorkspaceWrite);
        assert!(from_ws.contains("--bind / /") && from_ws.contains(&hide));
        assert!(!from_ws.contains("--unshare-net"), "{from_ws}");
    }

    #[test]
    fn an_escalated_command_still_cannot_connect_out_nor_read_a_hidden_file() {
        if probe().bwrap.is_none() && landlock().is_none() {
            eprintln!("skipping: neither bwrap nor Landlock runs here");
            return;
        }
        if !Path::new("/usr/bin/python3").exists() {
            eprintln!("skipped: no python3 to open a socket with");
            return;
        }
        let (root, home, outside) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        std::fs::write(root.path().join("secret"), "topsecret").unwrap();
        let mut p = policy(Mode::ReadOnly, root.path(), home.path());
        p.hidden = vec![root.path().join("secret")];
        let run = |call: Mode, argv: &[&str]| {
            let argv: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
            let (mut cmd, confined) =
                super::super::command_within(&p.with_mode(call), Mode::ReadOnly, &argv).unwrap();
            cmd.current_dir(root.path());
            let out = cmd.output().unwrap();
            drop(confined);
            out
        };
        for call in [Mode::WorkspaceWrite, Mode::Unconfined] {
            let out = run(call, &["python3", "-c", CONNECT_OUT]);
            assert_no_connection(
                &p,
                &format!("{call:?} escalated from read-only"),
                !out.status.success(),
                &String::from_utf8_lossy(&out.stderr),
                &format!("{out:?}"),
            );
            let read = run(call, &["cat", "secret"]);
            assert!(
                !String::from_utf8_lossy(&read.stdout).contains("topsecret"),
                "{call:?} under {} read the hidden file: {read:?}",
                backend(&p)
            );
            let out = run(call, &["sh", "-c", "echo w > inside"]);
            assert!(
                out.status.success(),
                "{call:?} under {} could not write the folder: {out:?}",
                backend(&p)
            );
        }
        let target = outside.path().join("wide");
        let write = format!("echo w > '{}'", target.display());
        let out = run(Mode::WorkspaceWrite, &["sh", "-c", &write]);
        assert!(
            !out.status.success(),
            "WorkspaceWrite under {} wrote outside the folder: {out:?}",
            backend(&p)
        );
        let out = run(Mode::Unconfined, &["sh", "-c", &write]);
        assert!(
            out.status.success(),
            "Unconfined under {} could not write outside the folder: {out:?}",
            backend(&p)
        );
        assert!(target.is_file());
    }

    #[test]
    fn bwrap_binds_the_protected_folders_read_only_over_the_writable_one() {
        let (root, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::create_dir(root.path().join(".git")).unwrap();
        let p = policy(Mode::WorkspaceWrite, root.path(), home.path());
        let args = bwrap_args(&p, p.mode, Path::new("/bin/ls"), &["-l".into()]);
        let joined = args.join(" ");
        let root_s = root.path().display().to_string();
        let git = root.path().join(".git").display().to_string();
        let at = |needle: &str| joined.find(needle).unwrap();
        assert!(at(&format!("--bind {root_s} {root_s}")) < at(&format!("--ro-bind {git} {git}")));
        assert!(!joined.contains("--unshare-net"));
        assert!(joined.ends_with("-- /bin/ls -l"));
        let ro = bwrap_args(
            &p.with_mode(Mode::ReadOnly),
            Mode::ReadOnly,
            Path::new("/bin/ls"),
            &[],
        );
        assert!(ro.contains(&"--unshare-net".to_string()));
        assert!(!ro.join(" ").contains(&format!("--bind {root_s}")));
    }
}

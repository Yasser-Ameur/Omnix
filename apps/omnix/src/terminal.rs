//! A real pseudo-terminal per session (`docs/omnix.md`
//! 4.10, `docs/omnix.md` 4.10's terminal section). `omnix
//! serve` already hand-rolls its own HTTP and SSE (`serve.rs`); this module
//! is the pty side of it: `portable_pty` for the OS-specific half (ConPTY
//! on Windows, a real pty plus `setsid` on Unix), one reader thread per
//! terminal that fans bytes out over a `broadcast` channel the same way
//! `Sessions::sender` fans turn events out, and no protocol of its own: the
//! wire format is raw output bytes, base64 wrapped in the same SSE `data:`
//! line `serve.rs` already writes for every other stream.
//!
//! Tree-kill. `portable_pty::Child::kill` only signals the direct child
//! (`WinChild::do_kill` calls `TerminateProcess` on the shell's own handle;
//! the Unix `ChildKiller` sends `SIGHUP` to the shell's own pid), so a
//! program the shell spawned (an editor, a dev server) would survive the
//! shell's own death. `close()` instead kills the whole tree through
//! `omnix::process::kill_tree`, the one tree kill, with its pid 0 guard: on
//! Windows, `taskkill /T /F` against the shell's pid (the standard tool for
//! this since ConPTY does not hand back a job object here); on Unix, `pty_
//! system::openpty`'s slave puts the shell in its own new session via
//! `setsid` (`portable_pty::unix::UnixMasterPty::spawn_command`), so the
//! shell's pid is also its process group id, and a SIGKILL to that group
//! reaches the whole tree in one signal.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::broadcast;

use crate::ids;

/// Backpressure for one terminal's output fan-out: a shell that outputs
/// faster than a stalled `GET .../events` reader drains just drops the
/// oldest chunks for that one lagging subscriber (`broadcast::error::
/// RecvError::Lagged`, handled the same way `serve_events` already handles
/// a lagging turn-events reader), never blocks the pty reader thread.
const OUTPUT_CHANNEL_CAP: usize = 2048;

pub struct TerminalHandle {
    pub id: String,
    pub session_id: String,
    pub shell: String,
    pub cwd: String,
    writer: Mutex<Box<dyn Write + Send>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    tx: broadcast::Sender<Vec<u8>>,
    closed: AtomicBool,
}

impl std::fmt::Debug for TerminalHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalHandle")
            .field("id", &self.id)
            .field("session_id", &self.session_id)
            .field("shell", &self.shell)
            .field("cwd", &self.cwd)
            .finish()
    }
}

impl TerminalHandle {
    pub fn subscribe(&self) -> broadcast::Receiver<Vec<u8>> {
        self.tx.subscribe()
    }

    pub fn write_input(&self, bytes: &[u8]) -> Result<()> {
        let mut w = self.writer.lock().unwrap();
        w.write_all(bytes)?;
        w.flush()?;
        Ok(())
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        let master = self.master.lock().unwrap();
        master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("resize pty")
    }

    /// Only the tests read the pid and the liveness apart: `close` checks
    /// both under one hold of the child lock.
    #[cfg(test)]
    fn pid(&self) -> Option<u32> {
        self.child.lock().unwrap().process_id()
    }

    /// `Ok(None)` from `try_wait` means still running; anything else (exited,
    /// or the check itself failed) counts as not running for `is_running`'s
    /// purpose, which is "safe to say the tab is gone".
    #[cfg(test)]
    fn is_running(&self) -> bool {
        matches!(self.child.lock().unwrap().try_wait(), Ok(None))
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Kills the shell's whole process tree, idempotent. See the module
    /// doc for why a plain `Child::kill` is not enough. The check, the pid
    /// and the kill share one hold of the child lock, so no other thread
    /// can reap the shell in between and leave its pid free for Unix to
    /// hand to an unrelated group.
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut child = self.child.lock().unwrap();
        if matches!(child.try_wait(), Ok(None))
            && let Some(pid) = child.process_id()
        {
            omnix::process::kill_tree(pid);
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[derive(Clone)]
pub struct Terminals(Arc<Mutex<HashMap<String, Arc<TerminalHandle>>>>);

impl Terminals {
    pub fn new() -> Terminals {
        Terminals(Arc::new(Mutex::new(HashMap::new())))
    }

    /// Opens a new pty running the local default shell (`OMNIX_SHELL` first,
    /// then `pwsh`/`powershell` on Windows or `$SHELL`/`bash` elsewhere) in
    /// `cwd`, and starts the one reader thread that owns fanning its output
    /// out over `broadcast`.
    pub fn open(&self, session_id: &str, cwd: &str) -> Result<Arc<TerminalHandle>> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("open pty")?;
        let (shell, args) = default_shell();
        let mut cmd = CommandBuilder::new(&shell);
        cmd.args(&args);
        cmd.cwd(cwd);
        cmd.env("TERM", "xterm-256color");
        let child = pair
            .slave
            .spawn_command(cmd)
            .with_context(|| format!("spawn {shell}"))?;
        // The slave side is only needed to spawn the child; on Unix holding
        // it open past that leaks the pty's read side never reaching EOF.
        drop(pair.slave);
        let reader = pair.master.try_clone_reader().context("clone pty reader")?;
        let writer = pair.master.take_writer().context("take pty writer")?;
        let (tx, _rx) = broadcast::channel(OUTPUT_CHANNEL_CAP);
        let id = format!("term-{}", ids::new_run_id());
        let handle = Arc::new(TerminalHandle {
            id: id.clone(),
            session_id: session_id.to_string(),
            shell,
            cwd: cwd.to_string(),
            writer: Mutex::new(writer),
            master: Mutex::new(pair.master),
            child: Mutex::new(child),
            tx,
            closed: AtomicBool::new(false),
        });
        spawn_reader(handle.clone(), reader);
        self.0.lock().unwrap().insert(id, handle.clone());
        Ok(handle)
    }

    pub fn get(&self, id: &str) -> Option<Arc<TerminalHandle>> {
        self.0.lock().unwrap().get(id).cloned()
    }

    pub fn close(&self, id: &str) {
        let removed = self.0.lock().unwrap().remove(id);
        if let Some(handle) = removed {
            handle.close();
        }
    }

    /// Every terminal a session opened, for `DELETE /sessions/{id}`: a
    /// deleted session leaves no shell behind.
    pub fn close_session(&self, session_id: &str) {
        // Taken out under the lock, closed outside it: a close waits on
        // `taskkill` and the shell's exit, and every other terminal route
        // needs this lock meanwhile.
        let doomed: Vec<Arc<TerminalHandle>> = {
            let mut map = self.0.lock().unwrap();
            let ids: Vec<String> = map
                .iter()
                .filter(|(_, h)| h.session_id == session_id)
                .map(|(id, _)| id.clone())
                .collect();
            ids.iter().filter_map(|id| map.remove(id)).collect()
        };
        for handle in doomed {
            handle.close();
        }
    }

    /// Every terminal still open, for `omnix serve`'s own shutdown path: a
    /// `Ctrl+C` kills every open shell before the process exits.
    pub fn close_all(&self) {
        let mut map = self.0.lock().unwrap();
        for (_, handle) in map.drain() {
            handle.close();
        }
    }
}

impl Default for Terminals {
    fn default() -> Terminals {
        Terminals::new()
    }
}

fn spawn_reader(handle: Arc<TerminalHandle>, mut reader: Box<dyn Read + Send>) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    // No receivers yet (no `GET .../events` attached) is not
                    // an error: the chunk is simply not replayed, the same
                    // tradeoff `Sessions::sender`'s broadcast makes for turn
                    // events between a turn starting and a client's first
                    // `GET .../events`.
                    let _ = handle.tx.send(buf[..n].to_vec());
                }
                Err(_) => break,
            }
        }
        handle.closed.store(true, Ordering::SeqCst);
    });
}

#[cfg(windows)]
fn default_shell() -> (String, Vec<String>) {
    if let Ok(custom) = std::env::var("OMNIX_SHELL") {
        return (custom, Vec::new());
    }
    for candidate in ["pwsh.exe", "powershell.exe"] {
        if on_path(candidate) {
            return (candidate.to_string(), Vec::new());
        }
    }
    ("powershell.exe".to_string(), Vec::new())
}

#[cfg(windows)]
fn on_path(exe: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| dir.join(exe).is_file())
}

#[cfg(not(windows))]
fn default_shell() -> (String, Vec<String>) {
    if let Ok(custom) = std::env::var("OMNIX_SHELL") {
        return (custom, Vec::new());
    }
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string());
    (shell, Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Drains `rx` until `needle` shows up or `timeout` runs out, answering
    /// a PowerShell/PSReadLine cursor-position query (`ESC[6n`) with a fake
    /// `ESC[1;1R` along the way; a real terminal frontend always answers
    /// this one, and without it PSReadLine's own prompt setup blocks
    /// forever waiting for a reply nobody sends.
    fn read_until(
        handle: &TerminalHandle,
        rx: &mut broadcast::Receiver<Vec<u8>>,
        needle: &str,
        timeout: Duration,
    ) -> String {
        let mut collected = String::new();
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            match rx.try_recv() {
                Ok(chunk) => {
                    collected.push_str(&String::from_utf8_lossy(&chunk));
                    if collected.contains("\u{1b}[6n") {
                        let _ = handle.write_input(b"\x1b[1;1R");
                    }
                    if collected.contains(needle) {
                        break;
                    }
                }
                Err(broadcast::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(30));
                }
                Err(_) => break,
            }
        }
        collected
    }

    #[test]
    fn a_shell_echoes_resizes_and_leaves_no_survivor_on_close() {
        let terms = Terminals::new();
        let cwd = std::env::temp_dir();
        let handle = terms
            .open("test-session", cwd.to_str().unwrap())
            .expect("open pty");
        let mut rx = handle.subscribe();

        // A newline-terminated echo, cross shell (cmd, pwsh and posix
        // shells all understand `echo`).
        handle
            .write_input(b"echo omnix-term-ok\r\n")
            .expect("write input");
        let out = read_until(&handle, &mut rx, "omnix-term-ok", Duration::from_secs(20));
        assert!(
            out.contains("omnix-term-ok"),
            "expected the echoed marker in {out:?}"
        );

        handle.resize(100, 40).expect("resize");
        assert!(handle.is_running(), "shell should still be running");

        let pid = handle.pid();
        let id = handle.id.clone();
        terms.close(&id);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!handle.is_running(), "shell must be dead after close");
        if let Some(pid) = pid {
            assert!(!process_alive(pid), "pid {pid} must not survive close");
        }
        assert!(terms.get(&id).is_none());
    }

    #[cfg(unix)]
    fn process_alive(pid: u32) -> bool {
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }

    #[cfg(windows)]
    fn process_alive(pid: u32) -> bool {
        let out = omnix::process::command("tasklist")
            .args(["/FI", &format!("PID eq {pid}")])
            .output();
        match out {
            Ok(o) => String::from_utf8_lossy(&o.stdout).contains(&pid.to_string()),
            Err(_) => false,
        }
    }
}

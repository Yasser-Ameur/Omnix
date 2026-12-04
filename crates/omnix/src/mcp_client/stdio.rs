//! A stdio MCP server: one child, started through
//! `process::command` in a `process::Tree` that kills it and everything it
//! started on close (a Job Object on Windows, also when this process dies),
//! newline delimited JSON-RPC on its stdin and stdout. One reader thread
//! hands each answer to the request waiting on its id and every other
//! message to the client; a line past [`super::LINE_CAP`] ends the
//! connection rather than growing without bound, as Codex's bounded stdio
//! transport does. One writer thread owns stdin, so a server that stops
//! reading never blocks a call, a Stop, a timeout or a cancel notice (each
//! line waits in the writer's queue). The last 2 KiB of stderr are kept for
//! a failure's reason.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio as Piped};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::Value;

use super::{Error, OnMessage, Transport, hold, wait_answer};
use crate::process::{self, Tree};

/// How much of the server's stderr a failure quotes.
const STDERR_TAIL: usize = 2048;

/// A running stdio server ([`Transport`]).
pub struct Stdio {
    /// Lines for the writer thread, each one whole message and its end.
    writer: Sender<String>,
    pending: Arc<Mutex<HashMap<u64, Sender<Value>>>>,
    /// Why the connection ended, once it has.
    dead: Arc<Mutex<Option<String>>>,
    tree: Arc<Tree>,
    child: Mutex<Child>,
}

impl Stdio {
    /// Starts `command` in `cwd`. `on_message` gets every message that is
    /// not an answer to a request of ours and may return the answer to a
    /// request of the server's.
    pub fn spawn(
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        cwd: &Path,
        on_message: OnMessage,
    ) -> Result<Stdio, Error> {
        // A relative path (`./srv`) names a file in the folder the server
        // runs in, never in Omnix's own.
        let given = Path::new(command);
        let anchored;
        let command = if !given.is_absolute() && given.components().count() > 1 {
            anchored = cwd.join(given).display().to_string();
            anchored.as_str()
        } else {
            command
        };
        let (program, lead) = resolve(command, &std::env::var_os("PATH").unwrap_or_default())
            .ok_or_else(|| Error::Transport(format!("{command} was not found")))?;
        let mut cmd = process::command(&program);
        if lead.is_empty() {
            cmd.args(args);
        } else {
            batch_line(&mut cmd, &lead[1], args);
        }
        cmd.envs(env)
            .current_dir(cwd)
            .stdin(Piped::piped())
            .stdout(Piped::piped())
            .stderr(Piped::piped());
        let (mut child, tree) = Tree::spawn_job(&mut cmd)
            .map_err(|e| Error::Transport(format!("could not start {command}: {e}")))?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            tree.kill();
            return Err(Error::Transport("the server's pipes did not open".into()));
        };
        let tree = Arc::new(tree);
        let pending: Arc<Mutex<HashMap<u64, Sender<Value>>>> = Arc::default();
        let dead: Arc<Mutex<Option<String>>> = Arc::default();
        let (writer, lines) = channel::<String>();
        {
            let (pending, dead) = (pending.clone(), dead.clone());
            std::thread::spawn(move || write_lines(stdin, lines, &pending, &dead));
        }
        let tail: Arc<Mutex<String>> = Arc::default();
        let (tail_done, tail_ended) = channel::<()>();
        {
            let tail = tail.clone();
            std::thread::spawn(move || {
                keep_tail(stderr, &tail);
                let _ = tail_done.send(());
            });
        }
        {
            let (writer, pending, dead) = (writer.clone(), pending.clone(), dead.clone());
            let tree = tree.clone();
            std::thread::spawn(move || {
                let why = read_messages(stdout, &pending, &writer, &on_message);
                // Whatever it left behind goes with it, and a server past
                // the line cap is stopped here; its last stderr lines are
                // read before the reason is set, a second at most.
                tree.kill();
                let _ = tail_ended.recv_timeout(std::time::Duration::from_secs(1));
                let stderr = hold(&tail).trim().to_string();
                let why = match stderr.is_empty() {
                    true => why,
                    false => format!("{why}: {stderr}"),
                };
                hold(&dead).get_or_insert(why);
                // Every waiting request reads the reason once its sender
                // is gone.
                hold(&pending).clear();
            });
        }
        Ok(Stdio {
            writer,
            pending,
            dead,
            tree,
            child: Mutex::new(child),
        })
    }
}

const CAP_REASON: &str = "the server sent a message past the 8 MiB line cap";

/// The writer thread: each queued line to stdin, in order; a failed write
/// ends the connection, every waiting request reading why.
fn write_lines(
    mut stdin: ChildStdin,
    lines: Receiver<String>,
    pending: &Mutex<HashMap<u64, Sender<Value>>>,
    dead: &Mutex<Option<String>>,
) {
    for line in lines {
        if let Err(e) = stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.flush())
        {
            hold(dead).get_or_insert(format!("writing to the server failed: {e}"));
            hold(pending).clear();
            return;
        }
    }
}

/// Queues `msg` for the writer thread.
fn send_line(writer: &Sender<String>, msg: &Value) -> Result<(), Error> {
    let mut text = msg.to_string();
    text.push('\n');
    writer
        .send(text)
        .map_err(|_| Error::Closed("the server's input is closed".into()))
}

/// A batch file's command line for `cmd.exe /d /s /c`: the whole line in
/// one pair of quotes, which `/s` strips, the file's path and each
/// argument quoted where it holds a space or a character cmd reads, so a
/// path with a space keeps its quotes (`cmd /C <path>` alone loses them).
#[cfg(windows)]
fn batch_line(cmd: &mut std::process::Command, path: &str, args: &[String]) {
    use std::os::windows::process::CommandExt;
    let mut line = quote_arg(path);
    for a in args {
        line.push(' ');
        line.push_str(&quote_arg(a));
    }
    cmd.raw_arg(format!("/d /s /c \"{line}\""));
}

#[cfg(not(windows))]
fn batch_line(cmd: &mut std::process::Command, path: &str, args: &[String]) {
    cmd.arg(path).args(args);
}

/// `arg` quoted for a Windows command line when it needs to be: an inner
/// quote escaped with a backslash, as the C runtime reads it.
#[cfg_attr(not(windows), allow(dead_code))]
fn quote_arg(arg: &str) -> String {
    let plain = !arg.is_empty()
        && !arg.chars().any(|c| {
            c.is_whitespace() || matches!(c, '"' | '&' | '|' | '<' | '>' | '^' | '(' | ')')
        });
    if plain {
        arg.to_string()
    } else {
        format!("\"{}\"", arg.replace('"', "\\\""))
    }
}

/// Reads one message per line until the stream ends or a line passes the
/// cap; returns why it stopped.
fn read_messages(
    stdout: impl Read,
    pending: &Mutex<HashMap<u64, Sender<Value>>>,
    writer: &Sender<String>,
    on_message: &OnMessage,
) -> String {
    let mut reader = BufReader::new(stdout);
    loop {
        let line = match read_bounded_line(&mut reader, super::LINE_CAP) {
            Ok(Some(line)) => line,
            Ok(None) => return "the server exited".to_string(),
            Err(LineError::TooLong) => return CAP_REASON.to_string(),
            Err(LineError::Io(e)) => return format!("reading the server failed: {e}"),
        };
        let Ok(msg) = serde_json::from_slice::<Value>(&line) else {
            // A log line on stdout is the server's mistake, not a reason to
            // drop the connection.
            continue;
        };
        if let Some(id) = super::answer_id(&msg) {
            if let Some(tx) = hold(pending).remove(&id) {
                let _ = tx.send(msg);
            }
            continue;
        }
        if let Some(reply) = on_message(&msg) {
            let _ = send_line(writer, &reply);
        }
    }
}

/// Why [`read_bounded_line`] stopped.
pub(crate) enum LineError {
    TooLong,
    Io(std::io::Error),
}

/// One line without its end, at most `cap` bytes; `None` at the end of the
/// stream.
pub(crate) fn read_bounded_line(
    reader: &mut impl BufRead,
    cap: usize,
) -> Result<Option<Vec<u8>>, LineError> {
    let mut line = Vec::new();
    loop {
        let buf = reader.fill_buf().map_err(LineError::Io)?;
        if buf.is_empty() {
            return Ok((!line.is_empty()).then_some(line));
        }
        let (take, done) = match buf.iter().position(|&b| b == b'\n') {
            Some(at) => (at + 1, true),
            None => (buf.len(), false),
        };
        if line.len() + take > cap + 1 {
            return Err(LineError::TooLong);
        }
        line.extend_from_slice(&buf[..take]);
        reader.consume(take);
        if done {
            while matches!(line.last(), Some(b'\n' | b'\r')) {
                line.pop();
            }
            return Ok(Some(line));
        }
    }
}

fn keep_tail(stderr: impl Read, tail: &Mutex<String>) {
    let mut reader = BufReader::new(stderr);
    let mut chunk = [0u8; 1024];
    while let Ok(n) = reader.read(&mut chunk) {
        if n == 0 {
            break;
        }
        let mut t = hold(tail);
        t.push_str(&String::from_utf8_lossy(&chunk[..n]));
        if t.len() > STDERR_TAIL {
            let mut cut = t.len() - STDERR_TAIL;
            while !t.is_char_boundary(cut) {
                cut += 1;
            }
            t.drain(..cut);
        }
    }
}

impl Transport for Stdio {
    fn request(
        &self,
        id: u64,
        msg: &Value,
        deadline: Instant,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Value, Error> {
        let (tx, rx) = channel();
        hold(&self.pending).insert(id, tx);
        if let Some(why) = hold(&self.dead).clone() {
            hold(&self.pending).remove(&id);
            return Err(Error::Closed(why));
        }
        if let Err(e) = send_line(&self.writer, msg) {
            hold(&self.pending).remove(&id);
            return Err(e);
        }
        let answer = wait_answer(&rx, deadline, cancel, || {
            hold(&self.dead)
                .clone()
                .unwrap_or_else(|| "the server exited".into())
        });
        if answer.is_err() {
            hold(&self.pending).remove(&id);
        }
        answer
    }

    fn notify(&self, msg: &Value) -> Result<(), Error> {
        send_line(&self.writer, msg)
    }

    fn closed(&self) -> Option<String> {
        hold(&self.dead).clone()
    }

    fn close(&self) {
        self.tree.kill();
        let mut child = hold(&self.child);
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for Stdio {
    fn drop(&mut self) {
        self.close();
    }
}

/// The program to start for `command` and the arguments that lead before
/// the server's own: a path or a name found on `path`. On Windows a bare
/// name (`npx`, `uvx`) is looked up with each `PATHEXT` extension, as the
/// shell would, and a `.cmd` or `.bat` runs through `cmd /C`, which
/// `CreateProcess` needs for a batch file. `None` when nothing is found.
pub fn resolve(command: &str, path: &std::ffi::OsStr) -> Option<(PathBuf, Vec<String>)> {
    let found = find_program(command, path)?;
    let batch = cfg!(windows)
        && found
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"));
    if batch {
        let comspec = std::env::var_os("ComSpec")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("cmd.exe"));
        return Some((comspec, vec!["/C".to_string(), found.display().to_string()]));
    }
    Some((found, Vec::new()))
}

fn find_program(command: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
    let given = Path::new(command);
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .filter(|e| !e.is_empty())
            .map(str::to_string)
            .collect()
    } else {
        Vec::new()
    };
    let try_one = |candidate: &Path| -> Option<PathBuf> {
        if candidate.extension().is_some() && candidate.is_file() {
            return Some(candidate.to_path_buf());
        }
        for ext in &exts {
            let with = PathBuf::from(format!("{}{ext}", candidate.display()));
            if with.is_file() {
                return Some(with);
            }
        }
        (!cfg!(windows) && candidate.is_file()).then(|| candidate.to_path_buf())
    };
    if given.components().count() > 1 || given.is_absolute() {
        return try_one(given);
    }
    std::env::split_paths(path).find_map(|dir| try_one(&dir.join(command)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_past_the_cap_is_refused_and_a_short_one_read_whole() {
        let mut ok = BufReader::new(&b"{\"a\":1}\r\nrest"[..]);
        assert_eq!(
            read_bounded_line(&mut ok, 64).ok().flatten().unwrap(),
            b"{\"a\":1}"
        );
        assert_eq!(
            read_bounded_line(&mut ok, 64).ok().flatten().unwrap(),
            b"rest"
        );
        assert!(matches!(read_bounded_line(&mut ok, 64), Ok(None)));
        let long = [b'x'; 100];
        let mut reader = BufReader::with_capacity(8, &long[..]);
        assert!(matches!(
            read_bounded_line(&mut reader, 50),
            Err(LineError::TooLong)
        ));
    }

    /// A bare name is found on PATH with each PATHEXT extension on Windows,
    /// and a batch file runs through cmd /C.
    #[test]
    fn a_bare_name_resolves_on_path_and_a_batch_file_runs_through_cmd() {
        let dir = tempfile::tempdir().unwrap();
        let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
        std::fs::write(dir.path().join(name), "x").unwrap();
        let path = std::env::join_paths([dir.path()]).unwrap();
        let (program, lead) = resolve("tool", &path).expect("found");
        if cfg!(windows) {
            assert!(
                program
                    .to_string_lossy()
                    .to_lowercase()
                    .ends_with("cmd.exe")
            );
            assert_eq!(lead[0], "/C");
            // Found through PATHEXT's own spelling (`.CMD`) on a file
            // system that ignores case.
            assert!(lead[1].to_lowercase().ends_with("tool.cmd"), "{lead:?}");
        } else {
            assert_eq!(program, dir.path().join("tool"));
            assert!(lead.is_empty());
        }
        assert!(resolve("missing-tool", &path).is_none());
    }

    #[test]
    fn an_argument_with_a_space_or_a_quote_is_quoted_and_a_plain_one_is_not() {
        assert_eq!(quote_arg("plain"), "plain");
        assert_eq!(quote_arg("C:\\a b\\t.cmd"), "\"C:\\a b\\t.cmd\"");
        assert_eq!(quote_arg("say \"hi\""), "\"say \\\"hi\\\"\"");
        assert_eq!(quote_arg(""), "\"\"");
    }
}

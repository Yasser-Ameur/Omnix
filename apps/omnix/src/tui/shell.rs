//! `!` lines (`docs/omnix.md` 4.10's "Terminal client"): a
//! prompt starting with `!` runs the rest in the session's own terminal,
//! the pty `POST /sessions/{id}/terminals` opens, kept open across lines
//! so a `cd` holds for the next one. Codex and OpenCode run their `!` line
//! as a one shot process; this one goes through the session's terminal, so the shell is the one the desktop's terminal pane
//! runs.
//!
//! A pty mixes the shell's prompt, the echo of what was typed and the
//! command's output, with escape sequences between. So the client writes
//! the command between two marker lines it prints itself, each built so
//! the echoed text never holds the marker whole (`'OMNIX-BEG'+'IN-7'`
//! prints `OMNIX-BEGIN-7`), drops the escapes, and reads the output
//! between the printed markers and the exit code after the second.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::Result;

/// The marker lines' stem.
const MARK: &str = "OMNIX-";

/// The most bytes one line keeps of what the pty printed: the first
/// `HEAD_KEEP` (where the start marker is) and the newest `TAIL_KEEP`.
const HEAD_KEEP: usize = 256 * 1024;
const TAIL_KEEP: usize = 4 * 1024 * 1024;

/// The shell syntax a marker line is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Posix,
    PowerShell,
    Cmd,
}

/// The family of the shell `POST /sessions/{id}/terminals` named, by its
/// file name: `pwsh` and `powershell`, `cmd`, else a POSIX shell.
pub fn family_of(shell: &str) -> Family {
    let name = shell
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(shell)
        .to_ascii_lowercase();
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    match stem {
        "pwsh" | "powershell" => Family::PowerShell,
        "cmd" => Family::Cmd,
        _ => Family::Posix,
    }
}

/// What a freshly opened terminal is sent first: the shell's own history
/// file is left alone, so the wrapper lines never land in it.
pub fn setup(family: Family) -> &'static str {
    match family {
        Family::PowerShell => {
            "try { Set-PSReadLineOption -HistorySaveStyle SaveNothing } catch {}\r"
        }
        Family::Posix => "unset HISTFILE\r",
        Family::Cmd => "",
    }
}

/// The bytes that run `command` between the two markers, `nonce` keeping
/// one line's markers apart from another's. The command sits on its own
/// line inside a group (`{ }`, `. { }`, `( )`), so a trailing comment or
/// a line break in it never swallows the end marker.
pub fn script(family: Family, command: &str, nonce: &str) -> String {
    let command = command.replace("\r\n", "\r").replace('\n', "\r");
    match family {
        Family::Posix => format!(
            "printf '%s\\n' '{MARK}BEG''IN-{nonce}'; {{\r{command}\r}}; printf '%s\\n' \"{MARK}EN\"\"D-{nonce}:$?\"\r"
        ),
        Family::PowerShell => format!(
            "Write-Output ('{MARK}BEG'+'IN-{nonce}'); $global:LASTEXITCODE = 0; . {{\r{command}\r}}; $omnixOk = $?; Write-Output ('{MARK}EN'+'D-{nonce}:' + $(if ($LASTEXITCODE) {{ $LASTEXITCODE }} elseif (-not $omnixOk) {{ 1 }} else {{ 0 }}))\r"
        ),
        Family::Cmd => format!(
            "echo {MARK}BEG^IN-{nonce} & (\r{command}\r) & call echo {MARK}EN^D-{nonce}:%^errorlevel%\r"
        ),
    }
}

/// `raw` as plain lines: a CSI sequence dropped (a cursor move to a row as
/// a line break, a cursor forward as that many spaces), an OSC sequence
/// dropped to its end, any other escape dropped with the character after
/// it, `\r\n` read as one break, and a line a lone `\r` redrew keeping only
/// its last draw.
pub fn strip(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                let mut params = String::new();
                let mut fin = None;
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        fin = Some(c);
                        break;
                    }
                    params.push(c);
                }
                match fin {
                    Some('H' | 'f') => out.push('\n'),
                    Some('C') => {
                        let n: usize = params.parse().unwrap_or(1).min(400);
                        out.push_str(&" ".repeat(n));
                    }
                    _ => {}
                }
            }
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out.replace("\r\n", "\n")
        .split('\n')
        .map(|line| line.rsplit('\r').next().unwrap_or(line).trim_end())
        .collect::<Vec<_>>()
        .join("\n")
}

/// What one `!` line printed so far: whether its start marker came, the
/// lines after it, and the exit code once its end marker came (`Some(None)`
/// for an end marker with no code).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Read {
    pub begun: bool,
    pub output: String,
    pub ended: Option<Option<i64>>,
}

/// Reads `plain` (`strip`'s) for the markers of line `nonce`.
pub fn read(plain: &str, nonce: &str) -> Read {
    let begin = format!("{MARK}BEGIN-{nonce}");
    let end = format!("{MARK}END-{nonce}:");
    let mut out = Read::default();
    let mut lines = Vec::new();
    for line in plain.split('\n') {
        let trimmed = line.trim();
        if !out.begun {
            out.begun = trimmed == begin;
            continue;
        }
        if let Some(code) = trimmed.strip_prefix(&end) {
            out.ended = Some(code.trim().parse().ok());
            break;
        }
        lines.push(line);
    }
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    out.output = lines.join("\n");
    if !out.output.is_empty() {
        out.output.push('\n');
    }
    out
}

/// The terminal a line runs in: write its input, close it. Its output
/// arrives on the channel `ShellTerminal` reads, `None` once it closed.
pub trait Pty: Send {
    fn write(&self, bytes: &[u8]) -> Result<()>;
    fn close(&self);
}

/// How one `!` line ended.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub output: String,
    pub exit_code: Option<i64>,
    pub interrupted: bool,
    /// The terminal is gone (the shell exited, or the line was stopped):
    /// the next line opens a fresh one.
    pub closed: bool,
}

/// One session's terminal for `!` lines.
pub struct ShellTerminal {
    pty: Box<dyn Pty>,
    rx: mpsc::Receiver<Option<Vec<u8>>>,
    family: Family,
    started: bool,
}

impl ShellTerminal {
    pub fn new(pty: Box<dyn Pty>, rx: mpsc::Receiver<Option<Vec<u8>>>, family: Family) -> Self {
        ShellTerminal {
            pty,
            rx,
            family,
            started: false,
        }
    }

    /// Runs `command` and waits for its end marker, or for `cancel` (the
    /// terminal is then closed, its tree killed, and what it printed kept),
    /// or for the terminal to close. A cursor position ask (`ESC [ 6 n`,
    /// which ConPTY and PSReadLine wait on) is answered as a terminal
    /// would; on Windows a terminal silent for its first second is
    /// answered once anyway, since its ask may have gone out before this
    /// client was listening.
    pub fn run(&mut self, command: &str, cancel: &AtomicBool) -> Result<Outcome> {
        if !self.started {
            self.started = true;
            if cfg!(windows) && self.quiet_for(Duration::from_secs(1), cancel) {
                self.pty.write(b"\x1b[1;1R")?;
            }
            self.pty.write(setup(self.family).as_bytes())?;
        }
        // A fresh 128 bit random nonce per line: a command
        // that prints a counter's marker can no longer end its line early
        // or fake its code.
        let nonce = fresh_nonce()?;
        self.pty
            .write(script(self.family, command, &nonce).as_bytes())?;
        let mut head: Vec<u8> = Vec::new();
        let mut tail: Vec<u8> = Vec::new();
        let mut dropped = false;
        let mut ended_at: Option<Instant> = None;
        let finish = |head: &[u8], tail: &[u8], dropped: bool| {
            let mut text = String::from_utf8_lossy(head).into_owned();
            if dropped {
                text.push_str("\n\u{2026} output not kept \u{2026}\n");
            }
            text.push_str(&String::from_utf8_lossy(tail));
            read(&strip(&text), &nonce)
        };
        loop {
            if cancel.load(Ordering::Relaxed) {
                self.pty.close();
                let got = finish(&head, &tail, dropped);
                return Ok(Outcome {
                    output: got.output,
                    exit_code: None,
                    interrupted: true,
                    closed: true,
                });
            }
            match self.rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Some(chunk)) => {
                    if chunk.windows(4).any(|w| w == b"\x1b[6n") {
                        self.pty.write(b"\x1b[1;1R")?;
                    }
                    if head.len() < HEAD_KEEP {
                        head.extend_from_slice(&chunk);
                    } else {
                        tail.extend_from_slice(&chunk);
                        if tail.len() > TAIL_KEEP {
                            let cut = tail.len() - TAIL_KEEP;
                            tail.drain(..cut);
                            dropped = true;
                        }
                    }
                    let window = if tail.is_empty() {
                        &head[..]
                    } else {
                        &tail[..]
                    };
                    let from = window.len().saturating_sub(8192);
                    let recent = strip(&String::from_utf8_lossy(&window[from..]));
                    if ended_at.is_none() && recent.contains(&format!("{MARK}END-{nonce}:")) {
                        ended_at = Some(Instant::now());
                    }
                }
                Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let got = finish(&head, &tail, dropped);
                    return Ok(Outcome {
                        output: got.output,
                        exit_code: got.ended.flatten(),
                        interrupted: false,
                        closed: true,
                    });
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            // The end marker's code and line break may come a chunk later.
            if let Some(at) = ended_at {
                let got = finish(&head, &tail, dropped);
                if got.ended.is_some_and(|code| code.is_some())
                    || at.elapsed() > Duration::from_millis(500)
                {
                    return Ok(Outcome {
                        output: got.output,
                        exit_code: got.ended.flatten(),
                        interrupted: false,
                        closed: false,
                    });
                }
            }
        }
    }

    /// Whether nothing came for `wait`; whatever did come is answered (a
    /// cursor ask) and dropped, since no line has started yet.
    fn quiet_for(&mut self, wait: Duration, cancel: &AtomicBool) -> bool {
        let deadline = Instant::now() + wait;
        let mut quiet = true;
        // A stop during the wait stops it.
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            match self.rx.recv_timeout(left.min(Duration::from_millis(50))) {
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Ok(Some(chunk)) => {
                    quiet = false;
                    if chunk.windows(4).any(|w| w == b"\x1b[6n") {
                        let _ = self.pty.write(b"\x1b[1;1R");
                    }
                }
                _ => break,
            }
        }
        quiet
    }

    pub fn close(&self) {
        self.pty.close();
    }
}

/// 32 hex digits from the OS's random source. A source that fails is the
/// line's error, never a guessable clock and pid nonce.
fn fresh_nonce() -> Result<String> {
    nonce_from(getrandom::fill)
}

fn nonce_from<E: std::fmt::Display>(
    fill: impl FnOnce(&mut [u8]) -> std::result::Result<(), E>,
) -> Result<String> {
    let mut bytes = [0u8; 16];
    fill(&mut bytes).map_err(|e| anyhow::anyhow!("no random source for the line's marker: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// The text `!!` sends the model: the command, its exit code and its
/// output in a fenced block.
pub fn as_message(command: &str, output: &str, exit_code: Option<i64>) -> String {
    let code = match exit_code {
        Some(code) => format!("exit {code}"),
        None => "no exit code".to_string(),
    };
    // One backtick longer than the longest run in the output, so no output
    // closes the block early.
    let mut longest = 0;
    let mut run = 0;
    for c in output.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat((longest + 1).max(3));
    format!(
        "Output of !{command} ({code}):\n{fence}\n{}\n{fence}",
        output.trim_end_matches('\n')
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shell_family_is_read_from_its_file_name() {
        assert_eq!(family_of("pwsh.exe"), Family::PowerShell);
        assert_eq!(
            family_of("C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"),
            Family::PowerShell
        );
        assert_eq!(family_of("C:\\Windows\\system32\\cmd.exe"), Family::Cmd);
        assert_eq!(family_of("/bin/bash"), Family::Posix);
        assert_eq!(family_of("zsh"), Family::Posix);
    }

    /// The echoed script never holds a marker whole; only the shell's own
    /// printing joins it.
    #[test]
    fn a_script_never_echoes_its_markers_whole() {
        for family in [Family::Posix, Family::PowerShell, Family::Cmd] {
            let text = script(family, "ls # list\nls -a", "7");
            assert!(!text.contains("OMNIX-BEGIN-7"), "{text}");
            assert!(!text.contains("OMNIX-END-7"), "{text}");
            assert!(text.contains("ls # list\rls -a\r"), "{text}");
            assert!(text.ends_with('\r'));
        }
    }

    #[test]
    fn strip_drops_escapes_and_keeps_a_redrawn_lines_last_draw() {
        let raw = "\u{1b}[32mgreen\u{1b}[0m\r\n\u{1b}]0;title\u{7}50%\r100%\r\na\u{1b}[3Cb\u{1b}[5;1Hnext";
        assert_eq!(strip(raw), "green\n100%\na   b\nnext");
    }

    #[test]
    fn read_takes_the_lines_between_the_printed_markers_and_the_code() {
        let plain = "PS C:\\w> Write-Output ('OMNIX-BEG'+'IN-3'); ...\n>> ls\nOMNIX-BEGIN-3\nfile-a\nfile-b\n\nOMNIX-END-3:2\nPS C:\\w>";
        assert_eq!(
            read(plain, "3"),
            Read {
                begun: true,
                output: "file-a\nfile-b\n".into(),
                ended: Some(Some(2)),
            }
        );
        // Another line's markers are not this one's.
        assert!(!read(plain, "4").begun);
        let partial = read("OMNIX-BEGIN-1\nhalf", "1");
        assert_eq!(partial.output, "half\n");
        assert_eq!(partial.ended, None);
    }

    #[test]
    fn bang_bang_sends_the_command_its_code_and_its_output_fenced() {
        assert_eq!(
            as_message("cargo test", "ok\n", Some(0)),
            "Output of !cargo test (exit 0):\n```\nok\n```"
        );
        assert!(
            as_message("cat a.md", "```rust\n```", None)
                .starts_with("Output of !cat a.md (no exit code):\n````\n")
        );
        // A longer run in the output gets a longer fence still.
        assert!(as_message("x", "a ````` b", Some(0)).contains("\n``````\na"));
        assert_ne!(fresh_nonce().unwrap(), fresh_nonce().unwrap());
        assert_eq!(fresh_nonce().unwrap().len(), 32);
    }

    /// A random source that fails stops the line with an error rather
    /// than falling back to a guessable nonce.
    #[test]
    fn a_failing_random_source_is_an_error_not_a_weak_nonce() {
        let err = nonce_from(|_| Err("no entropy")).unwrap_err();
        assert!(format!("{err:#}").contains("no entropy"), "{err:#}");
        assert_eq!(
            nonce_from(|b: &mut [u8]| {
                b.fill(0xab);
                Ok::<(), &str>(())
            })
            .unwrap(),
            "ab".repeat(16)
        );
    }

    /// A real shell in a real pty, through the server's own terminal
    /// module: the output and exit code come back, a `cd` holds for the
    /// next line, and a stopped line closes its terminal.
    #[test]
    fn a_line_runs_in_a_real_pty_and_a_cd_holds_for_the_next() {
        let terms = crate::terminal::Terminals::new();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub").join("inside.txt"), "x").unwrap();
        let (mut term, handle) = local(&terms, dir.path());
        let none = AtomicBool::new(false);
        let out = term.run("echo omnix-said-hi", &none).unwrap();
        assert_eq!(out.output.trim(), "omnix-said-hi", "{out:?}");
        assert_eq!(out.exit_code, Some(0));
        assert!(!out.closed);
        let ls = if cfg!(windows) {
            "Get-ChildItem -Name"
        } else {
            "ls"
        };
        term.run("cd sub", &none).unwrap();
        let listed = term.run(ls, &none).unwrap();
        assert!(listed.output.contains("inside.txt"), "{listed:?}");
        let fail = if cfg!(windows) {
            "cmd /c exit 3"
        } else {
            "sh -c 'exit 3'"
        };
        assert_eq!(term.run(fail, &none).unwrap().exit_code, Some(3));
        let stop = AtomicBool::new(true);
        let stopped = term.run("echo never", &stop).unwrap();
        assert!(stopped.interrupted && stopped.closed);
        assert!(handle.is_closed());
    }

    /// The server's terminal module as a `Pty`, read on a thread that
    /// forwards its broadcast and says when it closed.
    fn local(
        terms: &crate::terminal::Terminals,
        cwd: &std::path::Path,
    ) -> (
        ShellTerminal,
        std::sync::Arc<crate::terminal::TerminalHandle>,
    ) {
        struct Local(std::sync::Arc<crate::terminal::TerminalHandle>);
        impl Pty for Local {
            fn write(&self, bytes: &[u8]) -> Result<()> {
                self.0.write_input(bytes)
            }
            fn close(&self) {
                self.0.close();
            }
        }
        let handle = terms.open("s", cwd.to_str().unwrap()).unwrap();
        let mut sub = handle.subscribe();
        let (tx, rx) = mpsc::channel();
        let watched = handle.clone();
        std::thread::spawn(move || {
            loop {
                match sub.try_recv() {
                    Ok(chunk) => {
                        if tx.send(Some(chunk)).is_err() {
                            return;
                        }
                    }
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                        if watched.is_closed() {
                            let _ = tx.send(None);
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {}
                    Err(_) => return,
                }
            }
        });
        let family = family_of(&handle.shell);
        (
            ShellTerminal::new(Box::new(Local(handle.clone())), rx, family),
            handle,
        )
    }
}

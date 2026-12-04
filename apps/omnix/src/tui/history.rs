//! The terminal's prompt history (`docs/omnix.md` 4.10's
//! "Terminal client"): `~/.omnix/history.jsonl`, one `{text, session, ts}`
//! line per submitted line, oldest first, at most `CAP` lines. Up and Down
//! walk one session's lines, Ctrl+Up and Ctrl+Down every session's, and
//! `/history` lists them by frecency. The idea is OpenCode's
//! (`packages/tui/src/prompt/history.tsx` keeps a JSONL file it rewrites
//! past its cap, `frecency.tsx` scores frequency over age); the code is
//! this file's own.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The most lines the file keeps; past it the oldest go.
pub const CAP: usize = 1000;

/// The file's name under the Omnix home.
pub const FILE_NAME: &str = "history.jsonl";

/// The lock two clients take before they touch the file.
const LOCK_NAME: &str = "history.lock";

/// `path` opened for writing (appending when `append`), created 0600 on
/// Unix so no other user reads a prompt.
fn private(path: PathBuf, append: bool) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true);
    if append {
        options.append(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Removes every `history.jsonl.<pid>.tmp` left by a client that died
/// mid rewrite. Called under the lock, so no live writer
/// is between creating its own and renaming it.
fn sweep(dir: &Path) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    let prefix = format!("{FILE_NAME}.");
    for entry in read.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&prefix) && name.ends_with(".tmp") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub text: String,
    pub session: String,
    /// Unix seconds.
    pub ts: i64,
}

#[derive(Debug, Default)]
pub struct History {
    path: Option<PathBuf>,
    entries: Vec<Entry>,
}

impl History {
    /// Reads `home`'s history, skipping a line that does not parse (a torn
    /// last line, a hand edit), keeping the newest `CAP`. A missing file is
    /// an empty history.
    pub fn load(home: &Path) -> History {
        let path = home.join(FILE_NAME);
        let mut entries = Self::load_from(&path);
        let over = entries.len().saturating_sub(CAP);
        entries.drain(..over);
        History {
            path: Some(path),
            entries,
        }
    }

    fn load_from(path: &Path) -> Vec<Entry> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    /// Appends one submitted line, unless it repeats the newest entry of
    /// the same session. Under an exclusive lock on `history.lock`, so two
    /// clients never lose each other's lines: the line is
    /// appended, the file read again (taking in the other clients' lines),
    /// and past `CAP` lines rewritten whole through a temporary file named
    /// for this process and renamed over it, so a crash never leaves it half
    /// written. Every file is created 0600 on Unix, from its first byte,
    /// since a prompt or a `!` line can carry a secret. A write that fails
    /// keeps the entry in memory and returns the error.
    pub fn push(&mut self, text: &str, session: &str, ts: i64) -> std::io::Result<()> {
        if text.trim().is_empty() {
            return Ok(());
        }
        if self
            .entries
            .iter()
            .rev()
            .find(|e| e.session == session)
            .is_some_and(|e| e.text == text)
        {
            return Ok(());
        }
        let entry = Entry {
            text: text.to_string(),
            session: session.to_string(),
            ts,
        };
        self.entries.push(entry.clone());
        let Some(path) = self.path.clone() else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let lock = private(path.with_file_name(LOCK_NAME), false)?;
        lock.lock()?;
        if let Some(dir) = path.parent() {
            sweep(dir);
        }
        let mut file = private(path.clone(), true)?;
        writeln!(
            file,
            "{}",
            serde_json::to_string(&entry).unwrap_or_default()
        )?;
        drop(file);
        let mut all = Self::load_from(&path);
        if all.len() > CAP {
            let over = all.len() - CAP;
            all.drain(..over);
            let mut body = String::new();
            for e in &all {
                body.push_str(&serde_json::to_string(e).unwrap_or_default());
                body.push('\n');
            }
            let tmp = path.with_file_name(format!("{FILE_NAME}.{}.tmp", std::process::id()));
            let _ = std::fs::remove_file(&tmp);
            let mut out = private(tmp.clone(), false)?;
            out.write_all(body.as_bytes())?;
            drop(out);
            std::fs::rename(&tmp, &path)?;
        }
        self.entries = all;
        Ok(())
    }

    /// The texts Up and Down walk, oldest first: `session`'s own, or every
    /// session's for `None`.
    pub fn texts(&self, session: Option<&str>) -> Vec<String> {
        self.entries
            .iter()
            .filter(|e| session.is_none_or(|s| e.session == s))
            .map(|e| e.text.clone())
            .collect()
    }

    /// How many times `text` was sent.
    pub fn uses(&self, text: &str) -> usize {
        self.entries.iter().filter(|e| e.text == text).count()
    }

    /// Every distinct text, the most frecent first: how often it was sent,
    /// divided by one plus the days since it was last sent (OpenCode's
    /// `calculateFrecency`), ties going to the newer.
    pub fn frecent(&self, now: i64) -> Vec<String> {
        let mut scored: Vec<(String, f64, i64)> = Vec::new();
        for e in &self.entries {
            match scored.iter_mut().find(|(t, ..)| *t == e.text) {
                Some((_, count, last)) => {
                    *count += 1.0;
                    *last = (*last).max(e.ts);
                }
                None => scored.push((e.text.clone(), 1.0, e.ts)),
            }
        }
        let score = |count: f64, last: i64| count / (1.0 + (now - last).max(0) as f64 / 86_400.0);
        scored.sort_by(|a, b| {
            score(b.1, b.2)
                .partial_cmp(&score(a.1, a.2))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(b.2.cmp(&a.2))
        });
        scored.into_iter().map(|(t, ..)| t).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_kept_per_session_and_read_back_across_a_restart() {
        let home = tempfile::tempdir().unwrap();
        let mut h = History::load(home.path());
        h.push("first", "s1", 10).unwrap();
        h.push("other", "s2", 11).unwrap();
        h.push("second", "s1", 12).unwrap();
        h.push("second", "s1", 13).unwrap();
        h.push("  ", "s1", 14).unwrap();
        let again = History::load(home.path());
        assert_eq!(again.texts(Some("s1")), ["first", "second"]);
        assert_eq!(again.texts(None), ["first", "other", "second"]);
        let raw = std::fs::read_to_string(home.path().join(FILE_NAME)).unwrap();
        assert_eq!(
            raw.lines().next().unwrap(),
            r#"{"text":"first","session":"s1","ts":10}"#
        );
    }

    /// Past 1,000 lines the oldest go, in memory and on disk, and a torn
    /// line is skipped on reading.
    #[test]
    fn the_file_keeps_at_most_a_thousand_lines() {
        let home = tempfile::tempdir().unwrap();
        let mut h = History::load(home.path());
        for i in 0..1005 {
            h.push(&format!("m{i}"), "s", i).unwrap();
        }
        let raw = std::fs::read_to_string(home.path().join(FILE_NAME)).unwrap();
        assert_eq!(raw.lines().count(), CAP);
        assert!(raw.starts_with(r#"{"text":"m5","#), "{}", &raw[..40]);
        std::fs::write(
            home.path().join(FILE_NAME),
            format!("{raw}{{\"text\":\"torn"),
        )
        .unwrap();
        let again = History::load(home.path());
        assert_eq!(again.texts(None).len(), CAP);
        assert_eq!(again.texts(None).last().unwrap(), "m1004");
    }

    /// On two threads: two clients writing
    /// past the cap at the same time keep each other's lines (each one's
    /// survivors are its newest, none missing between), the file is
    /// private on Unix, and no temporary file is left behind.
    #[test]
    fn two_writers_past_the_cap_keep_each_others_lines() {
        let home = tempfile::tempdir().unwrap();
        let writers: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|who| {
                let dir = home.path().to_path_buf();
                std::thread::spawn(move || {
                    let mut h = History::load(&dir);
                    for i in 0..CAP * 3 / 5 {
                        h.push(&format!("{who} {i}"), who, i as i64).unwrap();
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        let texts = History::load(home.path()).texts(None);
        assert_eq!(texts.len(), CAP);
        for who in ["a", "b"] {
            let mine: Vec<usize> = texts
                .iter()
                .filter_map(|t| t.strip_prefix(&format!("{who} ")))
                .map(|n| n.parse().unwrap())
                .collect();
            let last = CAP * 3 / 5 - 1;
            assert_eq!(mine.last(), Some(&last), "{who}'s newest line is kept");
            let first = last + 1 - mine.len();
            assert_eq!(
                mine,
                (first..=last).collect::<Vec<_>>(),
                "{who} lost a line"
            );
        }
        let left: Vec<_> = std::fs::read_dir(home.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(home.path().join(FILE_NAME))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    /// A temporary file a crashed client left is swept on
    /// the next write.
    #[test]
    fn a_crashed_clients_temporary_file_is_swept() {
        let home = tempfile::tempdir().unwrap();
        let stale = home.path().join(format!("{FILE_NAME}.99999.tmp"));
        std::fs::write(&stale, "half").unwrap();
        let other = home.path().join("notes.tmp");
        std::fs::write(&other, "mine").unwrap();
        let mut h = History::load(home.path());
        h.push("hello", "s", 1).unwrap();
        assert!(!stale.exists());
        assert!(other.exists(), "only history's own temporaries go");
    }

    #[test]
    fn frecency_puts_the_often_and_recently_sent_first() {
        let day = 86_400;
        let mut h = History::default();
        h.push("cargo test", "s", 0).unwrap();
        h.push("cargo test", "t", day).unwrap();
        h.push("cargo test", "u", 2 * day).unwrap();
        h.push("once, long ago", "s", 0).unwrap();
        h.push("once, today", "s", 10 * day).unwrap();
        assert_eq!(
            h.frecent(10 * day),
            ["once, today", "cargo test", "once, long ago"]
        );
        assert_eq!(h.frecent(3 * day)[0], "cargo test");
    }
}

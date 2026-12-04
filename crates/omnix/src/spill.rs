//! Oversized tool output spilled to disk, never lost
//! (`docs/omnix.md` 4.5): when the output cap cuts a result on the own
//! loop, the whole output is written to `<run folder>/tool-output/<tool
//! call id>.txt` and the cut's banner names that path and the bytes the
//! model did not get, so the model can read the middle back with
//! `read_file`. Gemini CLI saves a distilled tool's whole output to a file
//! and hands the model the path (`toolDistillationService.ts:126`), and the
//! DeepSeek harness keeps the full text beside a bounded preview
//! (`spill-policy/src/index.ts:107`); this is the same idea in this crate's
//! own shape, adapted, not copied.
//!
//! One file holds at most [`FILE_CAP`] bytes, and a run folder at most
//! [`SESSION_CAP`] across its spilled files, the oldest deleted first after
//! each write. A result holding an image or an attachment is never spilled
//! ([`holds_image`]). `run_command` streams its two outputs into
//! `<id>.stdout.part` and `<id>.stderr.part` while the command runs
//! ([`parts`]), and [`join_parts`] makes them one file once it ended.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// The folder under a run folder that holds the spilled files.
pub const DIR: &str = "tool-output";

/// The most one spilled file holds: past it the file keeps the output's
/// first bytes and its note says so.
pub const FILE_CAP: u64 = 50 * 1024 * 1024;

/// The most a run folder's spilled files hold together.
pub const SESSION_CAP: u64 = 500 * 1024 * 1024;

/// One output written to disk.
#[derive(Debug, Clone, PartialEq)]
pub struct Spilled {
    pub path: PathBuf,
    /// The bytes written.
    pub bytes: u64,
    /// Whether the file holds the whole output, not only its first
    /// [`FILE_CAP`] bytes.
    pub whole: bool,
}

impl Spilled {
    /// The `tool.result` item's `spilled` field (`docs/omnix.md` 4.10).
    pub fn to_json(&self) -> Value {
        json!({"path": self.path.display().to_string(), "bytes": self.bytes})
    }

    /// The words the banner gains: `dropped` bytes the model did not get.
    pub fn note(&self, dropped: usize) -> String {
        let path = self.path.display();
        if self.whole {
            format!("[... {dropped} bytes dropped; the whole output is at {path}]")
        } else {
            const MB: u64 = 1024 * 1024;
            let size = if self.bytes >= MB {
                format!("{} MB", self.bytes / MB)
            } else {
                format!("{} bytes", self.bytes)
            };
            format!("[... {dropped} bytes dropped; the first {size} of the output is at {path}]")
        }
    }
}

/// Where call `call_id`'s output goes under `run_dir`: [`stem`]`.txt`, or
/// `-2`, `-3` and on before `.txt` when that file is already there, so a
/// reused id never overwrites a file an earlier banner named.
pub fn file_path(run_dir: &Path, call_id: &str) -> PathBuf {
    let dir = run_dir.join(DIR);
    let stem = stem(call_id);
    let mut path = dir.join(format!("{stem}.txt"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{stem}-{n}.txt"));
        n += 1;
    }
    path
}

/// A file name for `call_id`: the id with any character but a letter, a
/// digit, `-` and `_` read as `_`, so a model's id never names a path of
/// its own, then eight hex digits of a hash of the id as written (FNV-1a),
/// so `a/b` and `a_b` never share a file.
fn stem(call_id: &str) -> String {
    let hash = call_id.bytes().fold(0x811c_9dc5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    });
    format!("{}-{hash:08x}", safe(call_id))
}

fn safe(call_id: &str) -> String {
    let id: String = call_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if id.is_empty() { "call".into() } else { id }
}

/// Writes `text`, at most [`FILE_CAP`] bytes of it, as call `call_id`'s
/// spilled output under `run_dir`, then keeps the folder under
/// [`SESSION_CAP`].
pub fn write(run_dir: &Path, call_id: &str, text: &[u8]) -> std::io::Result<Spilled> {
    write_capped(run_dir, call_id, text, FILE_CAP, SESSION_CAP)
}

fn write_capped(
    run_dir: &Path,
    call_id: &str,
    text: &[u8],
    file_cap: u64,
    session_cap: u64,
) -> std::io::Result<Spilled> {
    let path = file_path(run_dir, call_id);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let kept = &text[..text
        .len()
        .min(usize::try_from(file_cap).unwrap_or(usize::MAX))];
    std::fs::write(&path, kept)?;
    evict(run_dir, &path, session_cap);
    Ok(Spilled {
        path,
        bytes: kept.len() as u64,
        whole: kept.len() == text.len(),
    })
}

/// Deletes the oldest spilled files (by modification time, then name)
/// until the folder's finished files hold at most `cap` bytes; `keep`, the
/// file just written, and a command's `.part` files still being written
/// are never deleted. One run folder is scanned and pruned by one caller
/// at a time ([`folder_lock`]), so two spills ending together never count
/// or delete the same files. Best effort: a file that cannot be read or
/// removed is left.
fn evict(run_dir: &Path, keep: &Path, cap: u64) {
    let lock = folder_lock(run_dir);
    let _held = lock.lock().unwrap_or_else(|p| p.into_inner());
    let Ok(entries) = std::fs::read_dir(run_dir.join(DIR)) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf, u64)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let meta = e.metadata().ok().filter(std::fs::Metadata::is_file)?;
            // A part of a command still running in this process is left,
            // however long the command has been silent; one no live command
            // holds and untouched for `STALE_PART` is a crash's and goes like
            // any other.
            let fresh = meta
                .modified()
                .ok()
                .and_then(|m| m.elapsed().ok())
                .is_none_or(|age| age < STALE_PART);
            if path.extension().is_some_and(|x| x == "part") && (fresh || is_live(&path)) {
                return None;
            }
            Some((meta.modified().ok()?, path, meta.len()))
        })
        .collect();
    let mut total: u64 = files.iter().map(|(_, _, len)| len).sum();
    files.sort();
    for (_, path, len) in files {
        if total <= cap {
            break;
        }
        if path == keep {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= len;
        }
    }
}

/// The lock one run folder's eviction holds, shared by every spill into it.
fn folder_lock(run_dir: &Path) -> std::sync::Arc<std::sync::Mutex<()>> {
    type Locks =
        std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Arc<std::sync::Mutex<()>>>>;
    static LOCKS: std::sync::OnceLock<Locks> = std::sync::OnceLock::new();
    LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(run_dir.to_path_buf())
        .or_default()
        .clone()
}

/// How long a part file may go unwritten before eviction reads it as a
/// crash's, never to be joined.
const STALE_PART: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// The part files of commands running in this process: never evicted,
/// however long their command stays silent.
fn live() -> &'static std::sync::Mutex<std::collections::HashSet<PathBuf>> {
    static LIVE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> =
        std::sync::OnceLock::new();
    LIVE.get_or_init(Default::default)
}

fn is_live(path: &Path) -> bool {
    live()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains(path)
}

/// Removes `parts` and forgets them as live: a command that ended with a
/// whole capture, or never started.
pub fn discard(parts: &[&Path]) {
    let mut held = live().lock().unwrap_or_else(|p| p.into_inner());
    for part in parts {
        held.remove(*part);
        let _ = std::fs::remove_file(part);
    }
}

/// The two files `run_command` streams a command's stdout and stderr
/// into while it runs, made empty under `run_dir`.
pub fn parts(run_dir: &Path, call_id: &str) -> std::io::Result<[(PathBuf, std::fs::File); 2]> {
    let dir = run_dir.join(DIR);
    std::fs::create_dir_all(&dir)?;
    let id = stem(call_id);
    let open = |stream: &str| -> std::io::Result<(PathBuf, std::fs::File)> {
        let path = dir.join(format!("{id}.{stream}.part"));
        let file = std::fs::File::create(&path)?;
        live()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(path.clone());
        Ok((path, file))
    };
    Ok([open("stdout")?, open("stderr")?])
}

/// Makes call `call_id`'s spilled file from its two `parts`: stdout, a
/// line end when stdout did not end its last line and stderr is not empty,
/// then stderr, at most [`FILE_CAP`] bytes in all, as the result's text
/// reads them. `printed` is what each stream printed: the
/// file is whole only when it holds all of it, never when a part stopped
/// at its cap or on a failed write. The parts are removed either way.
pub fn join_parts(
    run_dir: &Path,
    call_id: &str,
    parts: [&Path; 2],
    printed: [u64; 2],
) -> std::io::Result<Spilled> {
    let joined = (|| {
        let path = file_path(run_dir, call_id);
        let mut out = std::fs::File::create(&path)?;
        let [out_len, err_len] = parts.map(|p| std::fs::metadata(p).map_or(0, |m| m.len()));
        let ends_line = out_len == 0 || {
            let mut file = std::fs::File::open(parts[0])?;
            std::io::Seek::seek(&mut file, std::io::SeekFrom::End(-1))?;
            let mut last = [0u8; 1];
            file.read_exact(&mut last)?;
            last[0] == b'\n'
        };
        let sep: &[u8] = if ends_line || err_len == 0 {
            b""
        } else {
            b"\n"
        };
        let total = printed[0] + sep.len() as u64 + printed[1];
        let mut left = FILE_CAP;
        let mut copy = |from: &mut dyn Read, left: &mut u64| -> std::io::Result<()> {
            let n = std::io::copy(&mut from.take(*left), &mut out)?;
            *left -= n;
            Ok(())
        };
        copy(&mut std::fs::File::open(parts[0])?, &mut left)?;
        copy(&mut &sep[..], &mut left)?;
        copy(&mut std::fs::File::open(parts[1])?, &mut left)?;
        out.flush()?;
        let bytes = FILE_CAP - left;
        evict(run_dir, &path, SESSION_CAP);
        Ok(Spilled {
            path,
            bytes,
            whole: bytes == total,
        })
    })();
    discard(&parts);
    joined
}

/// `capped` with `note` after its first banner (`Warning: truncated
/// output (...)`, a token estimate included) or, for a cut array, after
/// its `[omitted N items]` marker. `json` when `capped` is JSON text whose
/// banner sits inside a string, so the note is escaped there. A text with
/// neither gets the note on a line of its own at the end.
pub fn with_note(capped: &str, note: &str, json: bool) -> String {
    let note = if json {
        let quoted = Value::String(note.to_string()).to_string();
        quoted[1..quoted.len() - 1].to_string()
    } else {
        note.to_string()
    };
    use crate::truncate::{
        BANNER_LINES_END, BANNER_START, BANNER_TOKENS_END, OMITTED_END, OMITTED_START,
    };
    let end = capped.find(BANNER_START).and_then(|start| {
        let closed = start + capped[start..].find(BANNER_LINES_END)? + BANNER_LINES_END.len();
        let tokens = capped[closed..]
            .strip_prefix(", ~")
            .and_then(|rest| rest.find(BANNER_TOKENS_END))
            .map_or(0, |at| ", ~".len() + at + BANNER_TOKENS_END.len());
        Some(closed + tokens)
    });
    let end = end.or_else(|| {
        let start = capped.find(OMITTED_START)?;
        Some(start + capped[start..].find(OMITTED_END)? + OMITTED_END.len())
    });
    match end {
        Some(end) => format!("{} {note}{}", &capped[..end], &capped[end..]),
        None if json => capped.to_string(),
        None => format!("{capped}\n{note}"),
    }
}

/// Whether a result holds an image or an attachment anywhere: an object of
/// `type` `image`, a `data_base64`, an `image/` `media_type`, or an
/// `attachments` field. Such a result is never spilled: its bytes are not
/// text a model reads back from a file.
pub fn holds_image(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            map.get("type").is_some_and(|t| t == "image")
                || map.contains_key("data_base64")
                || map.contains_key("attachments")
                || map
                    .get("media_type")
                    .and_then(Value::as_str)
                    .is_some_and(|m| m.starts_with("image/"))
                || map.values().any(holds_image)
        }
        Value::Array(items) => items.iter().any(holds_image),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spill_writes_every_byte_under_the_run_folder_named_by_a_safe_id() {
        let dir = tempfile::tempdir().unwrap();
        let text = "x".repeat(100_000);
        let s = write(dir.path(), "toolu_01/../x", text.as_bytes()).unwrap();
        assert_eq!(s.path.parent().unwrap(), dir.path().join(DIR));
        let name = s.path.file_name().unwrap().to_string_lossy().to_string();
        assert!(
            name.starts_with("toolu_01____x-") && name.ends_with(".txt"),
            "{name}"
        );
        assert_eq!(std::fs::read_to_string(&s.path).unwrap(), text);
        assert_eq!((s.bytes, s.whole), (100_000, true));
        assert_eq!(s.to_json()["bytes"], 100_000);
    }

    /// Ids that read alike never share a file, and a reused
    /// id never overwrites a file a banner already named.
    #[test]
    fn two_ids_never_share_a_file_and_a_reused_id_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let a = write(dir.path(), "a/b", b"first").unwrap();
        let b = write(dir.path(), "a_b", b"second").unwrap();
        assert_ne!(a.path, b.path);
        let again = write(dir.path(), "a/b", b"third").unwrap();
        assert_ne!(again.path, a.path);
        assert!(
            again.path.to_string_lossy().ends_with("-2.txt"),
            "{again:?}"
        );
        assert_eq!(std::fs::read(&a.path).unwrap(), b"first");
        assert_eq!(std::fs::read(&again.path).unwrap(), b"third");
    }

    #[test]
    fn a_file_past_its_cap_keeps_the_first_bytes_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let s = write_capped(dir.path(), "c1", b"0123456789", 4, 100).unwrap();
        assert_eq!(std::fs::read(&s.path).unwrap(), b"0123");
        assert!(!s.whole);
        assert!(
            s.note(6).contains("the first 4 bytes of the output is at"),
            "{}",
            s.note(6)
        );
    }

    #[test]
    fn the_session_cap_evicts_the_oldest_files_first() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_capped(dir.path(), "a", &[b'a'; 6], 100, 100).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&a.path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let (part, _) = parts(dir.path(), "running")
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        std::fs::write(&part, [b'p'; 50]).unwrap();
        // A crash's part, untouched for an hour, is evicted.
        // A crash's part: no command of this process holds it.
        let stale = dir.path().join(DIR).join("crashed-0.stdout.part");
        std::fs::write(&stale, [b's'; 50]).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();
        let b = write_capped(dir.path(), "b", &[b'b'; 6], 100, 10).unwrap();
        assert!(!a.path.exists(), "the oldest went");
        assert!(b.path.exists(), "the newest stays");
        assert!(part.exists(), "a part being written stays");
        assert!(!stale.exists(), "a crash's part goes");
        // A part an hour silent whose command still runs here
        // stays.
        let [(quiet, _), (quiet_err, _)] = parts(dir.path(), "silent").unwrap();
        std::fs::write(&quiet, [b'q'; 50]).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&quiet)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();
        write_capped(dir.path(), "d", &[b'd'; 6], 100, 10).unwrap();
        assert!(quiet.exists(), "a live command's silent part stays");
        discard(&[&quiet, &quiet_err]);
        assert!(!quiet.exists() && !quiet_err.exists());
        // A file over the whole cap alone is still kept.
        let c = write_capped(dir.path(), "c", &[b'c'; 20], 100, 10).unwrap();
        assert!(c.path.exists());
        assert!(!b.path.exists());
    }

    #[test]
    fn two_parts_join_as_the_result_reads_them_and_go() {
        let dir = tempfile::tempdir().unwrap();
        let [(out, mut o), (err, mut e)] = parts(dir.path(), "c9").unwrap();
        o.write_all(b"out without a line end").unwrap();
        e.write_all(b"err\n").unwrap();
        drop((o, e));
        let s = join_parts(dir.path(), "c9", [&out, &err], [22, 4]).unwrap();
        assert_eq!(
            std::fs::read_to_string(&s.path).unwrap(),
            "out without a line end\nerr\n"
        );
        assert!(s.whole);
        assert!(!out.exists() && !err.exists());
        // A stream that printed more than its part holds (its
        // cap, a failed write) leaves a file that is not the whole output.
        let [(out, mut o), (err, _)] = parts(dir.path(), "c10").unwrap();
        o.write_all(b"kept\n").unwrap();
        drop(o);
        let s = join_parts(dir.path(), "c10", [&out, &err], [80 * 1024 * 1024, 0]).unwrap();
        assert!(!s.whole);
        assert_eq!(s.bytes, 5);
        assert!(
            s.note(9).contains("the first 5 bytes of the output is at"),
            "{}",
            s.note(9)
        );
        let big = Spilled {
            path: s.path.clone(),
            bytes: FILE_CAP,
            whole: false,
        };
        assert!(big.note(1).contains("the first 50 MB of the output is at"));
    }

    #[test]
    fn the_note_lands_after_the_banner_in_text_json_and_an_array() {
        let note = "[... 9 bytes dropped; the whole output is at C:\\x\\\"y.txt]";
        let text =
            "head\nWarning: truncated output (original size: 99 bytes, 3 lines dropped)\ntail";
        assert_eq!(
            with_note(text, note, false),
            format!(
                "head\nWarning: truncated output (original size: 99 bytes, 3 lines dropped) {note}\ntail"
            )
        );
        let tokens = "Warning: truncated output (original size: 99 bytes, 3 lines dropped), ~24 tokens estimated\nt";
        assert!(with_note(tokens, note, false).contains("tokens estimated [... 9"));
        let object = serde_json::json!({"content": format!("a\n{}\nb", &text[5..text.len() - 5])})
            .to_string();
        let noted = with_note(&object, note, true);
        let back: Value = serde_json::from_str(&noted).unwrap();
        assert!(back["content"].as_str().unwrap().contains(note), "{noted}");
        let array = r#"["a","[omitted 4 items]"]"#;
        let back: Value = serde_json::from_str(&with_note(array, note, true)).unwrap();
        assert_eq!(back[1], format!("[omitted 4 items] {note}"));
        assert_eq!(with_note("plain", "n", false), "plain\nn");
    }

    #[test]
    fn an_image_or_an_attachment_anywhere_is_never_spilled() {
        assert!(holds_image(
            &json!({"content": [{"type": "image", "source": {}}]})
        ));
        assert!(holds_image(
            &json!({"media_type": "image/png", "data_base64": "x"})
        ));
        assert!(holds_image(&json!([{"attachments": []}])));
        assert!(!holds_image(&json!({"content": "text", "type": "text"})));
    }
}

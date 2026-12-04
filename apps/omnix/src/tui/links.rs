//! Links in the transcript and `/copy` (`docs/omnix.md` 4.10's
//! "Terminal client"). A URL, a markdown link's text and a
//! path to an existing file under the session's folder are OSC 8
//! hyperlinks on a terminal known to take them and underlined everywhere;
//! `/copy` writes OSC 52 and the system clipboard. Codex carries its links
//! beside the drawn text and adds the OSC 8 bytes only when cells reach the
//! terminal (`tui/src/terminal_hyperlinks.rs`), and copies through the
//! native clipboard with OSC 52 as the unacknowledged other path
//! (`tui/src/clipboard_copy.rs`, its 100,000 byte cap); this file does the
//! same on ratatui's buffer, with its `ForcedWidth` cell option, in code of
//! its own.

use std::cell::RefCell;
use std::collections::HashMap;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::Rect;
use ratatui::style::Modifier;

/// Codex's cap on a link destination: a longer one stays plain text.
const MAX_URL_BYTES: usize = 8 * 1024;

/// Codex's cap on what OSC 52 carries.
pub const OSC52_MAX_BYTES: usize = 100_000;

/// Whether the terminal takes OSC 8 hyperlinks: Windows Terminal, iTerm2,
/// WezTerm, kitty, VS Code's, Ghostty and a VTE terminal do. `var` reads an
/// environment variable.
pub fn takes_osc8(var: &dyn Fn(&str) -> Option<String>) -> bool {
    let program = var("TERM_PROGRAM").unwrap_or_default().to_lowercase();
    let term = var("TERM").unwrap_or_default();
    var("WT_SESSION").is_some()
        || var("KITTY_WINDOW_ID").is_some()
        || var("VTE_VERSION")
            .and_then(|v| v.parse::<u32>().ok())
            .is_some_and(|v| v >= 5000)
        || matches!(
            program.as_str(),
            "iterm.app" | "wezterm" | "vscode" | "ghostty"
        )
        || term.contains("kitty")
}

/// Whether `text` holds a control character a terminal reads as the start
/// or end of a sequence: C0, DEL or C1 (a link target is
/// written inside `ESC ] 8 ;;`, so one BEL or ESC in it would end the link
/// and run the rest as raw escapes).
fn has_control(text: &str) -> bool {
    text.chars()
        .any(|c| (c as u32) < 0x20 || (0x7f..=0x9f).contains(&(c as u32)))
}

/// Whether a URL the model or a tool wrote may become a link: no control
/// character and a scheme of `http`, `https` or `mailto`. The `file://`
/// URLs the client builds itself from a resolved path go through
/// `has_control` alone.
pub fn safe_target(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    !has_control(url)
        && ["http://", "https://", "mailto:"]
            .iter()
            .any(|scheme| lower.starts_with(scheme))
}

/// Every `[text](url)` of a markdown paragraph, the pairs the renderer
/// underlined with their URL dropped; a pair whose text or target is not
/// safe (`safe_target`) is left out, so its text is only underlined.
pub fn markdown_links(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        let Some(close) = after.find("](") else {
            break;
        };
        let label = &after[..close];
        let tail = &after[close + 2..];
        let Some(end) = tail.find(')') else {
            break;
        };
        let target = &tail[..end];
        if !label.contains('[') && !label.is_empty() && !has_control(label) && safe_target(target) {
            out.push((label.to_string(), target.to_string()));
        }
        rest = &tail[end + 1..];
    }
    out
}

/// The markdown links of the transcript's prose, parsed once per paragraph
///  (the frame is drawn every 50 ms, and a whole transcript
/// read again each time is wasted work). Finished paragraphs never change,
/// so only the ones added since, and the reply still streaming, are read.
#[derive(Debug, Default)]
pub struct MarkdownCache {
    done: RefCell<(usize, Vec<(String, String)>)>,
    partial: RefCell<(String, Vec<(String, String)>)>,
}

impl MarkdownCache {
    /// Every link of `paragraphs` (in order) and of `partial`.
    pub fn links<'a>(
        &self,
        paragraphs: impl Iterator<Item = &'a str>,
        partial: Option<&str>,
    ) -> Vec<(String, String)> {
        let paragraphs: Vec<&str> = paragraphs.collect();
        let mut done = self.done.borrow_mut();
        // A transcript that shrank (a resume, a fork) is read again whole.
        if paragraphs.len() < done.0 {
            *done = (0, Vec::new());
        }
        for text in &paragraphs[done.0..] {
            done.1.extend(markdown_links(text));
        }
        done.0 = paragraphs.len();
        let mut out = done.1.clone();
        let partial = partial.unwrap_or_default();
        let mut cached = self.partial.borrow_mut();
        if cached.0 != partial {
            *cached = (partial.to_string(), markdown_links(partial));
        }
        out.extend(cached.1.iter().cloned());
        out
    }
}

/// One link on a row: the cells it covers and where it goes.
#[derive(Debug, Clone, PartialEq)]
struct Found {
    from: usize,
    to: usize,
    target: String,
}

/// The URLs in `chars` (`http://` or `https://` up to a space, a quote or
/// an angle bracket, trailing punctuation left out), as char ranges.
fn urls(chars: &[char]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let rest: String = chars[i..].iter().take(8).collect();
        if rest.starts_with("https://") || rest.starts_with("http://") {
            let mut end = i;
            while end < chars.len()
                && !chars[end].is_whitespace()
                && !matches!(chars[end], '"' | '\'' | '<' | '>' | '`')
            {
                end += 1;
            }
            while end > i
                && matches!(
                    chars[end - 1],
                    '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}'
                )
            {
                end -= 1;
            }
            if end - i > 8 {
                out.push((i, end));
            }
            i = end.max(i + 1);
        } else {
            i += 1;
        }
    }
    out
}

/// Words that look like a file path: a `/` or `\` in them, or a dot
/// extension, quotes, brackets and trailing punctuation and a `:<line>`
/// suffix left out.
fn path_words(chars: &[char]) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let mut i = 0;
    let stop = |c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '<' | '>' | ','
            )
    };
    while i < chars.len() {
        if stop(chars[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && !stop(chars[i]) {
            i += 1;
        }
        let mut end = i;
        while end > start && matches!(chars[end - 1], '.' | ';' | ':' | '!' | '?') {
            end -= 1;
        }
        let word: String = chars[start..end].iter().collect();
        // `src/a.rs:12` or `src/a.rs:12:4` names the file.
        let mut path = word.as_str();
        while let Some((head, tail)) = path.rsplit_once(':') {
            if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
                path = head;
            } else {
                break;
            }
        }
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        let looks = (path.contains('/') || path.contains('\\') || name.contains('.'))
            && !path.contains("://")
            && name.rfind('.').is_some_and(|d| d > 0 && d + 1 < name.len());
        if looks {
            let shown = start + path.chars().count();
            out.push((start, shown, path.to_string()));
        }
    }
    out
}

/// A `file://` URL for `path`, `/` separated, with the characters a URL
/// cannot carry escaped.
pub fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let text = text.strip_prefix("//?/").unwrap_or(&text);
    let mut out = String::from("file://");
    if !text.starts_with('/') {
        out.push('/');
    }
    for c in text.chars() {
        match c {
            ' ' => out.push_str("%20"),
            '%' => out.push_str("%25"),
            '#' => out.push_str("%23"),
            '?' => out.push_str("%3F"),
            c => out.push(c),
        }
    }
    out
}

/// How long a word that named no file stays unlinked before it is asked
/// again: a file the turn creates links within a few seconds.
const MISS_FOR: Duration = Duration::from_secs(5);

/// A folder and a word.
type Asked = (PathBuf, String);

/// Which path words name an existing file under the session's folder,
/// asked once per folder and word (a resumed session in
/// another folder asks again), a miss again after `MISS_FOR`: a redraw
/// every 50 ms never stats the disk each time.
#[derive(Debug, Default)]
pub struct Files {
    seen: RefCell<HashMap<Asked, (Option<PathBuf>, Instant)>>,
}

impl Files {
    fn resolve(&self, cwd: &Path, word: &str) -> Option<PathBuf> {
        self.resolve_at(cwd, word, Instant::now())
    }

    fn resolve_at(&self, cwd: &Path, word: &str, now: Instant) -> Option<PathBuf> {
        let key = (cwd.to_path_buf(), word.to_string());
        if let Some((hit, at)) = self.seen.borrow().get(&key)
            && (hit.is_some() || now.saturating_duration_since(*at) < MISS_FOR)
        {
            return hit.clone();
        }
        let found = (|| {
            let root = cwd.canonicalize().ok()?;
            let path = root.join(word).canonicalize().ok()?;
            (path.starts_with(&root) && path.is_file()).then_some(path)
        })();
        let mut seen = self.seen.borrow_mut();
        if seen.len() > 4096 {
            seen.clear();
        }
        seen.insert(key, (found.clone(), now));
        found
    }
}

/// Underlines every link on `area`'s rows of `buf` and, when `osc8`, makes
/// each one a hyperlink: its first cell carries the OSC 8 sequence, the
/// text and the closing sequence with a forced width of the cells it
/// covers, and the cells after it are skipped, so the escape bytes never
/// move the layout.
pub fn hyperlink(
    buf: &mut Buffer,
    area: Rect,
    osc8: bool,
    cwd: Option<&Path>,
    files: &Files,
    markdown: &[(String, String)],
) {
    for y in area.top()..area.bottom() {
        // The row's visible characters and the cell each sits in.
        let mut chars = Vec::new();
        let mut cells = Vec::new();
        for x in area.left()..area.right() {
            let symbol = buf[(x, y)].symbol();
            if symbol.is_empty() {
                continue;
            }
            let c = symbol.chars().next().unwrap_or(' ');
            chars.push(c);
            cells.push(x);
        }
        let mut found: Vec<Found> = urls(&chars)
            .into_iter()
            .map(|(from, to)| Found {
                from,
                to,
                target: chars[from..to].iter().collect(),
            })
            .collect();
        let taken = |found: &[Found], from: usize, to: usize| {
            found.iter().any(|f| from < f.to && f.from < to)
        };
        if let Some(cwd) = cwd {
            for (from, to, word) in path_words(&chars) {
                if !taken(&found, from, to)
                    && let Some(path) = files.resolve(cwd, &word)
                {
                    found.push(Found {
                        from,
                        to,
                        target: file_url(&path),
                    });
                }
            }
        }
        // A markdown link's text: an underlined run whose words match one.
        let mut i = 0;
        while i < chars.len() {
            if !buf[(cells[i], y)].modifier.contains(Modifier::UNDERLINED) {
                i += 1;
                continue;
            }
            let start = i;
            while i < chars.len() && buf[(cells[i], y)].modifier.contains(Modifier::UNDERLINED) {
                i += 1;
            }
            let run: String = chars[start..i].iter().collect();
            if !taken(&found, start, i)
                && let Some((_, url)) = markdown.iter().find(|(label, _)| *label == run)
            {
                found.push(Found {
                    from: start,
                    to: i,
                    target: url.clone(),
                });
            }
        }
        for link in found {
            if link.target.len() > MAX_URL_BYTES || link.from >= link.to {
                continue;
            }
            for &x in &cells[link.from..link.to] {
                buf[(x, y)].modifier.insert(Modifier::UNDERLINED);
            }
            // Checked again where the bytes are written, whatever found it.
            let safe = if link.target.starts_with("file://") {
                !has_control(&link.target)
            } else {
                safe_target(&link.target)
            };
            if !osc8 || !safe {
                continue;
            }
            let first = cells[link.from];
            let last = cells[link.to - 1];
            let width = last + buf[(last, y)].symbol().chars().count().max(1) as u16 - first;
            let mut text = String::new();
            for &x in &cells[link.from..link.to] {
                text.push_str(buf[(x, y)].symbol());
            }
            buf[(first, y)].set_symbol(&format!(
                "\u{1b}]8;;{}\u{1b}\\{text}\u{1b}]8;;\u{1b}\\",
                link.target
            ));
            if let Some(width) = NonZeroU16::new(width) {
                buf[(first, y)].set_diff_option(CellDiffOption::ForcedWidth(width));
            }
            for x in first + 1..first + width {
                buf[(x, y)].set_diff_option(CellDiffOption::Skip);
            }
        }
    }
}

/// OSC 52's bytes for `text`, `None` past `OSC52_MAX_BYTES`.
pub fn osc52(text: &str) -> Option<String> {
    (text.len() <= OSC52_MAX_BYTES).then(|| {
        format!(
            "\u{1b}]52;c;{}\u{7}",
            crate::browser_sidecar::base64_encode(text.as_bytes())
        )
    })
}

/// Puts `text` on the system clipboard through the platform's own tool:
/// `clip.exe` (UTF-16 with its byte order mark, which it reads as
/// Unicode), `pbcopy`, else the first of `wl-copy`, `xclip` and `xsel`
/// that runs.
pub fn system_copy(text: &str) -> anyhow::Result<()> {
    use std::io::Write;
    let tries: Vec<(&str, Vec<&str>, Vec<u8>)> = if cfg!(windows) {
        let mut bytes = vec![0xff, 0xfe];
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        vec![("clip", Vec::new(), bytes)]
    } else if cfg!(target_os = "macos") {
        vec![("pbcopy", Vec::new(), text.as_bytes().to_vec())]
    } else {
        vec![
            ("wl-copy", Vec::new(), text.as_bytes().to_vec()),
            (
                "xclip",
                vec!["-selection", "clipboard"],
                text.as_bytes().to_vec(),
            ),
            (
                "xsel",
                vec!["--clipboard", "--input"],
                text.as_bytes().to_vec(),
            ),
        ]
    };
    let mut last = anyhow::anyhow!("no clipboard tool ran");
    for (program, args, bytes) in tries {
        let child = omnix::process::command(program)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(e) => {
                last = anyhow::anyhow!("{program}: {e}");
                continue;
            }
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&bytes);
        }
        match child.wait() {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => last = anyhow::anyhow!("{program} exited {status}"),
            Err(e) => last = anyhow::anyhow!("{program}: {e}"),
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Style;

    fn row(buf: &Buffer, y: u16) -> Vec<String> {
        (0..buf.area.width)
            .map(|x| buf[(x, y)].symbol().to_string())
            .collect()
    }

    /// A URL becomes one OSC 8 cell of its own width with the rest of its
    /// cells skipped; without OSC 8 it is only underlined.
    #[test]
    fn a_url_is_one_hyperlinked_cell_wide_as_the_link() {
        let area = Rect::new(0, 0, 40, 1);
        let mut buf = Buffer::empty(area);
        buf.set_string(0, 0, "see https://example.com/a. ok", Style::default());
        hyperlink(&mut buf, area, true, None, &Files::default(), &[]);
        let cells = row(&buf, 0);
        assert_eq!(
            cells[4],
            "\u{1b}]8;;https://example.com/a\u{1b}\\https://example.com/a\u{1b}]8;;\u{1b}\\"
        );
        assert_eq!(
            buf[(4, 0)].diff_option,
            CellDiffOption::ForcedWidth(NonZeroU16::new(21).unwrap())
        );
        assert_eq!(buf[(5, 0)].diff_option, CellDiffOption::Skip);
        assert_eq!(buf[(25, 0)].symbol(), ".");
        assert!(buf[(24, 0)].modifier.contains(Modifier::UNDERLINED));

        let mut plain = Buffer::empty(area);
        plain.set_string(0, 0, "see https://example.com/a. ok", Style::default());
        hyperlink(&mut plain, area, false, None, &Files::default(), &[]);
        assert_eq!(plain[(4, 0)].symbol(), "h");
        assert!(plain[(4, 0)].modifier.contains(Modifier::UNDERLINED));
        assert!(!plain[(3, 0)].modifier.contains(Modifier::UNDERLINED));
    }

    /// A path to an existing file under the session's folder links to it;
    /// one outside the folder or naming no file stays plain.
    #[test]
    fn a_path_to_a_file_in_the_session_folder_links_as_a_file_url() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src").join("a.rs"), "x").unwrap();
        let area = Rect::new(0, 0, 60, 1);
        let mut buf = Buffer::empty(area);
        buf.set_string(
            0,
            0,
            "edited src/a.rs:12, not src/b.rs or ../x.rs",
            Style::default(),
        );
        let files = Files::default();
        hyperlink(&mut buf, area, true, Some(dir.path()), &files, &[]);
        let cell = buf[(7, 0)].symbol().to_string();
        let want = file_url(&dir.path().join("src").join("a.rs").canonicalize().unwrap());
        assert!(
            cell.starts_with(&format!("\u{1b}]8;;{want}\u{1b}\\src/a.rs")),
            "{cell:?}"
        );
        assert_eq!(buf[(15, 0)].symbol(), ":");
        assert_eq!(buf[(24, 0)].symbol(), "s", "src/b.rs names no file");
        assert!(!buf[(24, 0)].modifier.contains(Modifier::UNDERLINED));
    }

    /// The cache is per folder, and a word that named no
    /// file is asked again once `MISS_FOR` has passed.
    #[test]
    fn the_file_cache_is_per_folder_and_a_miss_expires() {
        let one = tempfile::tempdir().unwrap();
        let two = tempfile::tempdir().unwrap();
        std::fs::write(one.path().join("a.rs"), "x").unwrap();
        let files = Files::default();
        let now = Instant::now();
        assert!(files.resolve_at(one.path(), "a.rs", now).is_some());
        assert_eq!(
            files.resolve_at(two.path(), "a.rs", now),
            None,
            "another folder"
        );
        std::fs::write(two.path().join("a.rs"), "x").unwrap();
        assert_eq!(
            files.resolve_at(two.path(), "a.rs", now),
            None,
            "still cached"
        );
        assert!(
            files
                .resolve_at(
                    two.path(),
                    "a.rs",
                    now + MISS_FOR + Duration::from_millis(1)
                )
                .is_some()
        );
    }

    #[test]
    fn a_markdown_links_underlined_text_links_to_its_url() {
        assert_eq!(
            markdown_links("read [the docs](https://x.dev/d) and [b](mailto:u@x.dev) and [c](u)"),
            [
                ("the docs".to_string(), "https://x.dev/d".to_string()),
                ("b".to_string(), "mailto:u@x.dev".to_string())
            ]
        );
        let area = Rect::new(0, 0, 30, 1);
        let mut buf = Buffer::empty(area);
        buf.set_string(0, 0, "read ", Style::default());
        buf.set_string(
            5,
            0,
            "the docs",
            Style::default().add_modifier(Modifier::UNDERLINED),
        );
        let links = markdown_links("read [the docs](https://x.dev/d)");
        hyperlink(&mut buf, area, true, None, &Files::default(), &links);
        assert_eq!(
            buf[(5, 0)].symbol(),
            "\u{1b}]8;;https://x.dev/d\u{1b}\\the docs\u{1b}]8;;\u{1b}\\"
        );
    }

    /// A markdown target with a BEL and an ESC (which would
    /// end the link and run an OSC 52 write) or a scheme other than http,
    /// https and mailto never reaches an OSC 8 sequence; its text is only
    /// underlined.
    #[test]
    fn a_hostile_or_foreign_link_target_is_only_underlined() {
        let hostile = "read [docs](https://x\u{7}\u{1b}]52;c;aGk=\u{7}) now";
        assert!(markdown_links(hostile).is_empty());
        assert!(markdown_links("[run](javascript:alert(1))").is_empty());
        assert!(markdown_links("[c1](https://x\u{9b}31m)").is_empty());
        assert_eq!(markdown_links("[m](mailto:a@b.c)").len(), 1);
        assert!(!safe_target("file:///etc/passwd"));
        let area = Rect::new(0, 0, 30, 1);
        let mut buf = Buffer::empty(area);
        buf.set_string(
            0,
            0,
            "the docs",
            Style::default().add_modifier(Modifier::UNDERLINED),
        );
        let forged = vec![(
            "the docs".to_string(),
            "https://x\u{7}\u{1b}]52;c;aGk=".to_string(),
        )];
        hyperlink(&mut buf, area, true, None, &Files::default(), &forged);
        assert_eq!(buf[(0, 0)].symbol(), "t");
        assert!(buf[(0, 0)].modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn the_markdown_cache_reads_each_paragraph_once_and_a_shrunk_one_again() {
        let cache = MarkdownCache::default();
        let a = "[a](https://a.dev)";
        let b = "[b](https://b.dev)";
        assert_eq!(cache.links([a].into_iter(), None).len(), 1);
        assert_eq!(
            cache
                .links([a, b].into_iter(), Some("[c](https://c.dev)"))
                .len(),
            3
        );
        assert_eq!(cache.done.borrow().0, 2);
        assert_eq!(
            cache.links([b].into_iter(), None),
            [("b".to_string(), "https://b.dev".to_string())]
        );
    }

    #[test]
    fn osc8_is_taken_by_the_terminals_known_to_take_it() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert!(takes_osc8(&env(&[("WT_SESSION", "1")])));
        assert!(takes_osc8(&env(&[("TERM_PROGRAM", "iTerm.app")])));
        assert!(takes_osc8(&env(&[("VTE_VERSION", "6800")])));
        assert!(!takes_osc8(&env(&[("VTE_VERSION", "4000")])));
        assert!(!takes_osc8(&env(&[("TERM", "xterm-256color")])));
    }

    #[test]
    fn osc52_carries_the_text_base64_up_to_codexs_cap() {
        assert_eq!(osc52("hi").unwrap(), "\u{1b}]52;c;aGk=\u{7}");
        assert!(osc52(&"x".repeat(OSC52_MAX_BYTES + 1)).is_none());
        assert_eq!(file_url(Path::new("/w/a b#.rs")), "file:///w/a%20b%23.rs");
        assert_eq!(file_url(Path::new("C:\\w\\a.rs")), "file:///C:/w/a.rs");
    }
}

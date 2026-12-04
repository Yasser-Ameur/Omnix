//! `@` file references (`docs/omnix.md` 4.10's "Terminal
//! client"): the session folder's files for the completion popup, a fuzzy
//! rank over them, and the `@<path>` words of a sent message turned into
//! the turn's attachments, as the desktop sends a dropped file. The popup
//! is OpenCode's idea (`packages/tui/src/component/prompt/autocomplete.tsx`
//! lists files on `@` and inserts the chosen path); the walk, the rank and
//! the code are this file's own.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

/// The most paths one listing holds.
pub const MAX_ENTRIES: usize = 10_000;

/// How many matches the popup shows.
pub const SHOWN: usize = 8;

/// The desktop's own limits (`composer.js`), checked before anything is
/// read, as the server checks them again.
pub const MAX_ATTACHMENTS: usize = 5;
pub const MAX_ATTACHMENT_BYTES: u64 = 10 * 1024 * 1024;

const IMAGE_TYPES: &[(&str, &str)] = &[
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
];

/// `composer.js`'s `TEXT_EXTENSIONS`, word for word.
const TEXT_EXTENSIONS: &[&str] = &[
    "txt", "md", "json", "jsonl", "toml", "yaml", "yml", "csv", "log", "ini", "cfg", "xml", "html",
    "css", "rs", "py", "js", "mjs", "cjs", "ts", "tsx", "jsx", "go", "java", "kt", "c", "h", "cc",
    "cpp", "hpp", "cs", "rb", "php", "swift", "dart", "lua", "sh", "ps1", "bat", "sql",
];

/// The files under `cwd`, `/` separated and relative to it, at most
/// `MAX_ENTRIES`: git's own list in a git tree (tracked and untracked,
/// ignored files left out, so `.gitignore` is read exactly as git reads
/// it), else `walk`'s.
pub fn list(cwd: &Path) -> Vec<String> {
    git_files(cwd).unwrap_or_else(|| walk(cwd))
}

fn git_files(cwd: &Path) -> Option<Vec<String>> {
    let out = omnix::process::command("git")
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let mut files: Vec<String> = Vec::new();
    for path in out.stdout.split(|b| *b == 0) {
        if path.is_empty() {
            continue;
        }
        let path = String::from_utf8_lossy(path).into_owned();
        if !files.contains(&path) {
            files.push(path);
        }
        if files.len() >= MAX_ENTRIES {
            break;
        }
    }
    Some(files)
}

/// A breadth first walk of `cwd` outside git: `.git` and every hidden
/// folder skipped, the root `.gitignore`'s plain patterns honoured
/// (`ignored`), links never followed, at most `MAX_ENTRIES` files and as
/// many folders read.
pub fn walk(cwd: &Path) -> Vec<String> {
    let patterns = std::fs::read_to_string(cwd.join(".gitignore"))
        .map(|text| parse_gitignore(&text))
        .unwrap_or_default();
    let mut files = Vec::new();
    let mut queue: VecDeque<(PathBuf, String)> =
        VecDeque::from([(cwd.to_path_buf(), String::new())]);
    let mut folders = 0;
    while let Some((dir, rel)) = queue.pop_front() {
        folders += 1;
        if folders > MAX_ENTRIES {
            break;
        }
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = read.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                if name == ".git" || name.starts_with('.') || ignored(&patterns, &path, true) {
                    continue;
                }
                queue.push_back((entry.path(), path));
            } else if !ignored(&patterns, &path, false) {
                files.push(path);
                if files.len() >= MAX_ENTRIES {
                    return files;
                }
            }
        }
    }
    files
}

/// One `.gitignore` line this walk reads: its glob, whether it names only
/// folders (a trailing `/`), whether it is anchored to the root (a `/` at
/// its start or inside it) and whether it negates (`!`).
#[derive(Debug, Clone, PartialEq)]
struct Pattern {
    glob: String,
    dir_only: bool,
    anchored: bool,
    negate: bool,
}

fn parse_gitignore(text: &str) -> Vec<Pattern> {
    text.lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|line| {
            let (negate, line) = match line.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let (dir_only, line) = match line.strip_suffix('/') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let anchored = line.contains('/');
            Pattern {
                glob: line.trim_start_matches('/').to_string(),
                dir_only,
                anchored,
                negate,
            }
        })
        .collect()
}

/// Whether `path` (relative, `/` separated) is ignored: the last pattern
/// that matches decides, as git's do. An anchored pattern matches the
/// whole path, any other one any single component; a folder pattern
/// matches only a folder. `**` is read as `*` across separators.
fn ignored(patterns: &[Pattern], path: &str, is_dir: bool) -> bool {
    let mut out = false;
    for p in patterns {
        if p.dir_only && !is_dir {
            continue;
        }
        let hit = if p.anchored {
            glob(&p.glob, path)
        } else {
            path.rsplit('/')
                .next()
                .is_some_and(|name| glob(&p.glob, name))
        };
        if hit {
            out = !p.negate;
        }
    }
    out
}

/// `*` (any run, `/` included, as `**`), `?` (one character) and plain
/// characters, matched by a bounded two row table so no pattern can blow
/// up.
fn glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.replace("**", "*").chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut prev = vec![false; t.len() + 1];
    prev[0] = true;
    for &pc in &p {
        let mut next = vec![false; t.len() + 1];
        if pc == '*' {
            next[0] = prev[0];
        }
        for j in 1..=t.len() {
            next[j] = match pc {
                '*' => next[j - 1] || prev[j],
                '?' => prev[j - 1],
                c => prev[j - 1] && c == t[j - 1],
            };
        }
        prev = next;
    }
    prev[t.len()]
}

/// The paths matching `query` best first, at most `SHOWN`: every character
/// of the query in order (any case), a match inside the file's own name
/// beating one across folders, then fewer gaps, then the shorter path.
/// An empty query lists the first paths as they came.
pub fn rank(paths: &[String], query: &str) -> Vec<String> {
    if query.is_empty() {
        return paths.iter().take(SHOWN).cloned().collect();
    }
    let mut scored: Vec<(i64, &String)> = paths
        .iter()
        .filter_map(|path| score(path, query).map(|s| (s, path)))
        .collect();
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(a.1.len().cmp(&b.1.len()))
            .then(a.1.cmp(b.1))
    });
    scored
        .into_iter()
        .take(SHOWN)
        .map(|(_, p)| p.clone())
        .collect()
}

/// One pass over `path` per query, no allocation: the popup ranks up to
/// `MAX_ENTRIES` paths on every key and every frame.
fn score(path: &str, query: &str) -> Option<i64> {
    let name_at = path.rfind('/').map_or(0, |i| i + 1);
    let same = |a: char, b: char| a == b || a.to_lowercase().eq(b.to_lowercase());
    let mut rest = path.char_indices();
    let mut gaps = 0i64;
    let mut first = None;
    let mut last: Option<usize> = None;
    for q in query.chars() {
        let (at, c) = rest.by_ref().find(|(_, c)| same(*c, q))?;
        if let Some(end) = last
            && at != end
        {
            gaps += 1;
        }
        first.get_or_insert(at);
        last = Some(at + c.len_utf8());
    }
    let in_name = first.is_some_and(|f| f >= name_at);
    Some(if in_name { 1000 } else { 0 } - 10 * gaps - path.len() as i64 / 10)
}

/// The `@` word being typed at the end of `line`: the text after the last
/// `@` that starts a word, when no space follows it.
pub fn typing(line: &str) -> Option<&str> {
    let word = line.rsplit([' ', '\t', '\n']).next()?;
    word.strip_prefix('@')
}

/// One file of a turn, as `POST /sessions/{id}/turns` takes it.
#[derive(Debug, Clone, PartialEq)]
pub struct Attachment {
    pub name: String,
    pub mime: String,
    pub data: String,
}

/// Every `@<path>` word of `text` that names a file under `cwd`, each
/// once, as the word's path and the file it resolves to. A word is a file
/// only when it is relative with no `..`, and its path with every link
/// followed is still under `cwd`'s own resolved path (a
/// link in a cloned repository, `README.md -> ~/.ssh/id_rsa`, or an
/// absolute `@/etc/passwd` would otherwise go to the provider); anything
/// else stays plain text. Nothing is read here.
pub fn named_files(text: &str, cwd: &Path) -> Vec<(String, PathBuf)> {
    let Ok(root) = cwd.canonicalize() else {
        return Vec::new();
    };
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for word in text.split_whitespace() {
        let Some(rel) = word.strip_prefix('@') else {
            continue;
        };
        let rel = rel.trim_end_matches([',', '.', ';', ':', ')', '!', '?']);
        if rel.is_empty()
            || Path::new(rel).has_root()
            || Path::new(rel).is_absolute()
            || rel.contains(':')
            || rel.split(['/', '\\']).any(|part| part == "..")
        {
            continue;
        }
        let Ok(real) = root.join(rel).canonicalize() else {
            continue;
        };
        if !real.starts_with(&root)
            || !std::fs::symlink_metadata(&real).is_ok_and(|m| m.is_file())
            || out.iter().any(|(_, seen)| *seen == real)
        {
            continue;
        }
        out.push((rel.to_string(), real));
    }
    out
}

/// Every file `named_files` finds in `text`, read as an attachment, or
/// the desktop's words for why one cannot go.
#[cfg(test)]
pub fn attachments(text: &str, cwd: &Path) -> Result<Vec<Attachment>, String> {
    read_all(&check(text, cwd)?)
}

/// One `@` file checked against the desktop's limits by its metadata and
/// not read yet: the send reads it on its own thread, so a
/// 10 MB file never stalls the screen.
#[derive(Debug, Clone, PartialEq)]
pub struct Pending {
    pub word: String,
    pub name: String,
    pub mime: String,
    pub path: PathBuf,
}

/// Every file `named_files` finds in `text`, checked against the
/// desktop's limits without reading it, or the desktop's words for why
/// one cannot go.
pub fn check(text: &str, cwd: &Path) -> Result<Vec<Pending>, String> {
    let mut out = Vec::new();
    for (rel, path) in named_files(text, cwd) {
        // Gone since the popup listed it: said, never skipped in
        // silence.
        let meta = std::fs::metadata(&path).map_err(|_| format!("{rel} is gone"))?;
        let name = Path::new(&rel)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| rel.to_string());
        let mime = mime_of(&name);
        if out.len() >= MAX_ATTACHMENTS {
            return Err(format!(
                "@{rel}: at most {MAX_ATTACHMENTS} files per message"
            ));
        }
        if meta.len() > MAX_ATTACHMENT_BYTES {
            return Err(format!("@{rel}: over the 10 MB limit"));
        }
        let ext = extension(&name);
        if mime.is_empty() && !TEXT_EXTENSIONS.contains(&ext.as_str()) {
            return Err(format!(
                "@{rel}: only png, jpeg, gif and webp images or text files"
            ));
        }
        out.push(Pending {
            word: rel.clone(),
            name,
            mime: mime.to_string(),
            path,
        });
    }
    Ok(out)
}

/// The checked files read and base64 encoded, or which one could not be
/// read.
pub fn read_all(pending: &[Pending]) -> Result<Vec<Attachment>, String> {
    pending
        .iter()
        .map(|p| {
            let bytes = std::fs::read(&p.path)
                .map_err(|e| format!("@{}: could not be read ({e})", p.word))?;
            Ok(Attachment {
                name: p.name.clone(),
                mime: p.mime.clone(),
                data: crate::browser_sidecar::base64_encode(&bytes),
            })
        })
        .collect()
}

fn extension(name: &str) -> String {
    match name.rfind('.') {
        Some(dot) if dot > 0 => name[dot + 1..].to_lowercase(),
        _ => String::new(),
    }
}

/// What a file would go as, the `@` popup's description: `image`,
/// `text`, or `not attachable` for any other kind, by the desktop's rule.
pub fn kind_of(name: &str) -> &'static str {
    if !mime_of(name).is_empty() {
        "image"
    } else if TEXT_EXTENSIONS.contains(&extension(base(name)).as_str()) {
        "text"
    } else {
        "not attachable"
    }
}

fn base(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// The image type `name`'s extension implies, else empty for the server's
/// text rule (`composer.js`'s `attachmentMime` with no browser type).
pub fn mime_of(name: &str) -> &'static str {
    let ext = extension(name);
    IMAGE_TYPES
        .iter()
        .find(|(e, _)| *e == ext)
        .map_or("", |(_, m)| m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (path, body) in [
            ("src/main.rs", "fn main() {}"),
            ("src/tui/app.rs", "x"),
            ("README.md", "# hi"),
            ("target/debug/omnix.exe", "bin"),
            ("notes.log", "log"),
            (".hidden/secret.txt", "s"),
            ("keep.log", "k"),
        ] {
            let p = dir.path().join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        std::fs::write(dir.path().join(".gitignore"), "target/\n*.log\n!keep.log\n").unwrap();
        dir
    }

    /// Outside git the walk skips hidden folders and reads the root
    /// `.gitignore`: a folder pattern, a glob and a negation.
    #[test]
    fn the_walk_honours_the_root_gitignore_and_skips_hidden_folders() {
        let dir = tree();
        let files = walk(dir.path());
        assert_eq!(
            files,
            [
                ".gitignore",
                "README.md",
                "keep.log",
                "src/main.rs",
                "src/tui/app.rs"
            ]
        );
    }

    #[test]
    fn the_walk_stops_at_ten_thousand_files() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..(MAX_ENTRIES + 5) {
            std::fs::write(dir.path().join(format!("f{i}")), "").unwrap();
        }
        assert_eq!(walk(dir.path()).len(), MAX_ENTRIES);
    }

    #[test]
    fn rank_prefers_a_match_in_the_file_name_then_fewer_gaps() {
        let paths: Vec<String> = [
            "src/tui/app.rs",
            "apps/omnix/README.md",
            "src/main.rs",
            "docs/app-notes.md",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(rank(&paths, "app")[0], "src/tui/app.rs");
        assert_eq!(rank(&paths, "mainrs"), ["src/main.rs"]);
        assert!(rank(&paths, "zzz").is_empty());
        assert_eq!(rank(&paths, "").len(), 4);
    }

    /// An absolute path and a link out of the folder stay
    /// plain text; a link that stays inside still attaches.
    #[test]
    fn an_absolute_path_or_a_link_out_of_the_folder_is_never_attached() {
        let dir = tree();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("id_rsa"), "secret").unwrap();
        let absolute = outside.path().join("id_rsa");
        let text = format!("@{}", absolute.display());
        assert!(named_files(&text, dir.path()).is_empty(), "{text}");
        assert!(named_files("@/etc/passwd", dir.path()).is_empty());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&absolute, dir.path().join("README2.md")).unwrap();
            std::os::unix::fs::symlink(
                dir.path().join("src").join("main.rs"),
                dir.path().join("inside.rs"),
            )
            .unwrap();
            assert!(attachments("@README2.md", dir.path()).unwrap().is_empty());
            assert_eq!(attachments("@inside.rs", dir.path()).unwrap().len(), 1);
        }
    }

    #[test]
    fn typing_reads_the_at_word_at_the_end_of_the_line() {
        assert_eq!(typing("look at @src/ma"), Some("src/ma"));
        assert_eq!(typing("@"), Some(""));
        assert_eq!(typing("mail me@host.com"), None);
        assert_eq!(typing("@src/main.rs now"), None);
    }

    /// Each `@path` naming a file goes as the desktop sends a dropped
    /// file; a word naming none stays text, and a refused file is said in
    /// the desktop's words.
    #[test]
    fn at_words_naming_files_become_attachments_with_the_desktops_limits() {
        let dir = tree();
        std::fs::write(dir.path().join("shot.png"), [0x89, b'P', b'N', b'G']).unwrap();
        std::fs::write(dir.path().join("tool.exe"), "MZ").unwrap();
        let got = attachments(
            "read @src/main.rs, @shot.png and @nowhere.rs, again @src/main.rs",
            dir.path(),
        )
        .unwrap();
        assert_eq!(
            got,
            [
                Attachment {
                    name: "main.rs".into(),
                    mime: String::new(),
                    data: crate::browser_sidecar::base64_encode(b"fn main() {}"),
                },
                Attachment {
                    name: "shot.png".into(),
                    mime: "image/png".into(),
                    data: crate::browser_sidecar::base64_encode(&[0x89, b'P', b'N', b'G']),
                },
            ]
        );
        assert_eq!(
            attachments("@tool.exe", dir.path()).unwrap_err(),
            "@tool.exe: only png, jpeg, gif and webp images or text files"
        );
        assert!(
            attachments("@../outside.rs", dir.path())
                .unwrap()
                .is_empty()
        );
        for i in 0..6 {
            std::fs::write(dir.path().join(format!("f{i}.txt")), "x").unwrap();
        }
        let six = (0..6)
            .map(|i| format!("@f{i}.txt"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            attachments(&six, dir.path()).unwrap_err(),
            "@f5.txt: at most 5 files per message"
        );
    }
}

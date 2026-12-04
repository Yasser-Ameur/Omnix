//! CLAUDE.md, CLAUDE.local.md, `.claude/rules/*.md` and auto memory: what
//! Claude Code puts in front of the model before the first prompt, read the
//! same way so a workspace means the same thing under Omnix (`docs/omnix.md`
//! 4.15). User files first, then every ancestor of the cwd from the top down
//! (past a nested repository's own root, never the filesystem root itself),
//! then the project's `MEMORY.md`. Each file is its own `Contents of <path>`
//! section, `@path` imports follow it five hops deep, and a file loads once.
//! A folder below the cwd loads later, when the loop first reads or edits a
//! file under it (`Nested`).
//!
//! It also reads Cursor's project rules beside each
//! `.claude/rules` (cursor.com/docs/context/rules): `.cursor/rules/**/*.mdc`,
//! a rule with `alwaysApply: true` loaded up front as a rule without
//! `paths` is, one with `globs` (a list, or one line of globs split on its
//! commas) when the loop first reads or edits a file they match, as a
//! `paths` rule is. A rule with neither, which Cursor applies only when
//! its agent asks for it by description or the user names it, is not
//! loaded.

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use regex::Regex;
use serde_json::{Value, json};

use crate::model::{ToolHandler, ToolOutcome, ToolSpec};

/// Claude Code's own import depth: a file five imports away still loads.
const MAX_IMPORT_HOPS: u32 = 5;
/// `MEMORY.md` is an index; only its head is loaded up front.
const MEMORY_LINES: usize = 200;
/// ...and never more than this many bytes of it.
const MEMORY_BYTES: usize = 25 * 1024;
/// A sanitised project folder name longer than this carries a hash suffix.
const MAX_SLUG: usize = 200;
/// An imported file past this many bytes is cut, so one `@huge.log` cannot
/// push every request past the context window.
const IMPORT_BYTES: usize = 32 * 1024;
/// `.claude/rules` is walked this many folders deep at most.
const MAX_RULES_DEPTH: usize = 8;

/// Claude Code's own words, so the files carry the same weight.
const PREAMBLE: &str = "Codebase and user instructions are shown below. Be sure to adhere to \
these instructions. IMPORTANT: These instructions OVERRIDE any default behavior and you MUST \
follow them exactly as written.";

#[derive(Debug, Clone, Default)]
pub struct Instructions {
    pub text: String,
    pub files: Vec<PathBuf>,
    /// The AGENTS.md sections of `text` (imports included) under the same
    /// preamble, empty when none loaded: the part the `claude` CLI never
    /// loads itself, so the claude_code route still appends it.
    pub agents_md: String,
}

#[derive(Debug, Clone, Copy)]
enum Kind {
    User,
    Project,
    Local,
    Memory,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Kind::User => "user's private global instructions for all projects",
            Kind::Project => "project instructions, checked into the codebase",
            Kind::Local => "user's private project instructions, not checked in",
            Kind::Memory => "user's auto-memory, persists across conversations",
        }
    }
}

/// Everything loaded so far, as sections, with the canonical path of each
/// file so none loads twice (the cycle guard for imports as well).
#[derive(Default)]
struct Collector {
    seen: HashSet<PathBuf>,
    files: Vec<PathBuf>,
    sections: Vec<String>,
    /// The indices in `sections` that came from an AGENTS.md.
    agents: Vec<usize>,
    /// The canonical project folder (the cwd's git root, or the cwd): an
    /// import may reach anything under it without the user's approval.
    project: Option<PathBuf>,
    /// The canonical `~/.claude`, which holds the CLI's OAuth tokens
    /// (`.credentials.json`), settings that may carry keys and every other
    /// project's transcripts: only a user file may import from it.
    claude: Option<PathBuf>,
}

impl Collector {
    fn new(cwd: &Path, home: &Path) -> Collector {
        let project = super::find_git_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
        Collector {
            project: project.canonicalize().ok(),
            claude: home.join(".claude").canonicalize().ok(),
            ..Default::default()
        }
    }

    /// Loads `path`, then its imports. `scope` is the folder the top file
    /// speaks for: a project file, or an import, whose real target lies
    /// outside it and the project is refused, and so is one into
    /// `~/.claude` from anything but a user file, since Claude Code loads
    /// an import from outside the project only after the user approves it
    /// and Omnix has no approval for it yet (a cloned repository's
    /// `@~/.ssh/id_ed25519`, or its CLAUDE.local.md committed as a link to
    /// `~/.aws/credentials`, never reaches the model). A user file is the
    /// user's own: it may be a link anywhere and import from anywhere
    /// under home, as Claude Code lets it.
    fn add(&mut self, path: &Path, kind: Kind, home: &Path, scope: &Path, hops: u32) {
        let Ok(canon) = path.canonicalize() else {
            return;
        };
        if !canon.is_file() || self.seen.contains(&canon) || self.forbidden(&canon, kind) {
            return;
        }
        let user = matches!(kind, Kind::User);
        if hops > 0 || !user {
            let scope = scope.canonicalize().ok();
            let home = user.then(|| home.canonicalize().ok()).flatten();
            let trusted = self
                .project
                .iter()
                .chain(&scope)
                .chain(&home)
                .any(|root| canon.starts_with(root));
            if !trusted {
                return;
            }
        }
        // A binary file is not valid UTF-8 and is skipped, as Claude Code
        // skips an import it cannot read as text.
        let Ok(raw) = fs::read_to_string(&canon) else {
            return;
        };
        self.seen.insert(canon);
        let mut body = raw.trim_end().to_string();
        if hops > 0 && cut(&mut body, IMPORT_BYTES) {
            body.push_str(&format!(
                "\n\n> Imported file cut at {IMPORT_BYTES} bytes of {}.",
                raw.len()
            ));
        }
        self.push(path, kind, &body);
        if hops < MAX_IMPORT_HOPS {
            let dir = path.parent().unwrap_or(Path::new("."));
            for import in imports(&raw) {
                if let Some(resolved) = resolve_import(&import, dir, home) {
                    self.add(&resolved, kind, home, scope, hops + 1);
                }
            }
        }
    }

    /// Whether `canon` lies in `~/.claude` and `kind` is not a user file:
    /// only a user file may reach it, by import or by a repository's
    /// CLAUDE.md, CLAUDE.local.md or rule committed as a symlink into it.
    fn forbidden(&self, canon: &Path, kind: Kind) -> bool {
        !matches!(kind, Kind::User) && self.claude.as_ref().is_some_and(|c| canon.starts_with(c))
    }

    fn push(&mut self, path: &Path, kind: Kind, body: &str) {
        self.files.push(path.to_path_buf());
        self.sections.push(format!(
            "Contents of {} ({}):\n\n{body}",
            native(path),
            kind.label()
        ));
    }

    /// The `.md` files under a `.claude/rules` folder, subfolders included:
    /// with `touched` `None`, those with no `paths` front matter (loaded
    /// with CLAUDE.md); with `Some(file)`, those whose `paths` globs match
    /// `file`, relative to the folder holding `.claude`.
    fn rules(&mut self, rules_dir: &Path, kind: Kind, touched: Option<&Path>) {
        let base = rules_dir
            .parent()
            .and_then(Path::parent)
            .unwrap_or(rules_dir);
        // Cursor's rules are `.mdc` files under `.cursor/rules`.
        let cursor = rules_dir.parent().and_then(Path::file_name) == Some(".cursor".as_ref());
        // A project rule reached through a linked folder must still lie in
        // the project or the folder holding its `.claude` (see `add`).
        let scope = base.canonicalize().ok();
        for path in files_under(rules_dir, if cursor { "mdc" } else { "md" }) {
            let Ok(canon) = path.canonicalize() else {
                continue;
            };
            let inside = matches!(kind, Kind::User)
                || self
                    .project
                    .iter()
                    .chain(&scope)
                    .any(|root| canon.starts_with(root));
            if !inside || self.seen.contains(&canon) || self.forbidden(&canon, kind) {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            let (front, body) = super::parse_front_matter(&raw);
            let globs = match cursor {
                false => front.get("paths").map(|v| v.as_list()),
                // `alwaysApply` wins over `globs`, as in Cursor; a rule
                // with neither is no rule here.
                true if front.get("alwaysApply").and_then(|v| v.as_bool()) == Some(true) => None,
                true => match front.get("globs").map(|v| cursor_globs(&v.as_list())) {
                    Some(globs) if !globs.is_empty() => Some(globs),
                    _ => continue,
                },
            };
            let wanted = match (&globs, touched) {
                (None, None) => true,
                (Some(globs), Some(file)) => {
                    let rel = file.strip_prefix(base).unwrap_or(file);
                    globs.iter().any(|g| glob_matches(g, rel))
                }
                _ => false,
            };
            if wanted {
                self.seen.insert(canon);
                self.push(&path, kind, body.trim_end());
            }
        }
    }

    /// A folder's own instruction files, in Claude Code's order, with
    /// Codex's AGENTS.md in CLAUDE.md's place when `agents` (see `load`).
    fn folder(&mut self, dir: &Path, home: &Path, agents: bool) {
        self.add(&dir.join("CLAUDE.md"), Kind::Project, home, dir, 0);
        self.add(
            &dir.join(".claude").join("CLAUDE.md"),
            Kind::Project,
            home,
            dir,
            0,
        );
        if agents {
            let from = self.sections.len();
            self.add(&dir.join("AGENTS.md"), Kind::Project, home, dir, 0);
            self.agents.extend(from..self.sections.len());
        }
        self.rules(&dir.join(".claude").join("rules"), Kind::Project, None);
        self.rules(&dir.join(".cursor").join("rules"), Kind::Project, None);
        self.add(&dir.join("CLAUDE.local.md"), Kind::Local, home, dir, 0);
    }

    fn text(&self) -> String {
        with_preamble(&self.sections)
    }
}

fn with_preamble(sections: &[String]) -> String {
    if sections.is_empty() {
        return String::new();
    }
    format!("{PREAMBLE}\n\n{}", sections.join("\n\n"))
}

/// Loads what Claude Code loads at session start for `cwd`, with `home` the
/// user's home (the folder holding `.claude`).
///
/// Codex's AGENTS.md stands in for CLAUDE.md only when no CLAUDE.md exists
/// in any folder from the filesystem root to the cwd, and then only from
/// the git root down, the range Codex reads it in. A workspace that has a
/// CLAUDE.md anywhere above the cwd loads what Claude Code loads, which is
/// never an AGENTS.md.
pub fn load(cwd: &Path, home: &Path) -> Instructions {
    let mut c = Collector::new(cwd, home);
    let user = home.join(".claude");
    c.add(&user.join("CLAUDE.md"), Kind::User, home, &user, 0);
    c.rules(&user.join("rules"), Kind::User, None);
    let dirs = ancestors_top_down(cwd);
    // Home's own `.claude/CLAUDE.md` is the user file loaded above, not a
    // project file of a repository that sits under home.
    let no_claude_md = !dirs.iter().any(|d| {
        d.join("CLAUDE.md").is_file()
            || (d.as_path() != home && d.join(".claude").join("CLAUDE.md").is_file())
    });
    let git_root = super::find_git_root(cwd);
    for dir in &dirs {
        let agents = no_claude_md && git_root.as_ref().is_some_and(|r| dir.starts_with(r));
        c.folder(dir, home, agents);
    }
    if auto_memory_enabled(cwd, home)
        && let Some(dir) = memory_dir(cwd, home)
    {
        let path = dir.join("MEMORY.md");
        if let Ok(raw) = fs::read_to_string(&path) {
            let lines: Vec<&str> = raw.lines().collect();
            let mut body = lines[..lines.len().min(MEMORY_LINES)].join("\n");
            cut(&mut body, MEMORY_BYTES);
            if lines.len() > MEMORY_LINES || raw.len() > MEMORY_BYTES {
                body.push_str(&format!(
                    "\n\n> MEMORY.md is {} lines ({} bytes) and only the first \
                     {MEMORY_LINES} lines or {MEMORY_BYTES} bytes were loaded; keep the \
                     index short and move detail into topic files.",
                    lines.len(),
                    raw.len()
                ));
            }
            // The links are relative to the memory folder, which a relative
            // read_file would resolve against the cwd instead.
            let body = format!(
                "{}\n\n> The topic files linked above are in {}; open one with \
                 read_file on its absolute path there.",
                body.trim_end(),
                native(&dir)
            );
            c.push(&path, Kind::Memory, &body);
        }
    }
    let agents: Vec<String> = c.agents.iter().map(|&i| c.sections[i].clone()).collect();
    Instructions {
        text: c.text(),
        files: c.files,
        agents_md: with_preamble(&agents),
    }
}

/// `path` in the platform's one spelling: a cwd or home given with forward
/// slashes on Windows would otherwise print mixed separators, as Claude
/// Code never does.
fn native(path: &Path) -> String {
    let shown = path.display().to_string();
    if cfg!(windows) {
        shown.replace('/', "\\")
    } else {
        shown
    }
}

/// Cuts `text` to at most `max` bytes on a character boundary; true when it
/// was longer.
fn cut(text: &mut String, max: usize) -> bool {
    if text.len() <= max {
        return false;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    true
}

/// The file one section names in its `Contents of <path> (<label>):`
/// header, so a session can tell from its logged `reminder` items which
/// folders' files the model has already been sent. `text` is one section,
/// bare or wrapped in `<system-reminder>`, and only its first line counts:
/// a file or a hook whose body carries such a line cannot mark another
/// folder's files as sent.
pub fn section_file(text: &str) -> Option<PathBuf> {
    let text = text.strip_prefix("<system-reminder>\n").unwrap_or(text);
    let rest = text.lines().next()?.strip_prefix("Contents of ")?;
    [Kind::User, Kind::Project, Kind::Local, Kind::Memory]
        .iter()
        .find_map(|k| rest.strip_suffix(&format!(" ({}):", k.label())))
        .map(PathBuf::from)
}

/// Claude Code's auto memory folder for `cwd`:
/// `~/.claude/projects/<slug>/memory`, the slug taken from the repository's
/// main root (a worktree shares its main checkout's memory), or from `cwd`
/// outside any repository. `None` when no such folder exists.
pub fn memory_dir(cwd: &Path, home: &Path) -> Option<PathBuf> {
    let root = canonical_git_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let projects = home.join(".claude").join("projects");
    let name = slug(&root);
    let folder = if name.len() <= MAX_SLUG {
        projects.join(&name)
    } else {
        // A long name ends in a runtime-specific hash Omnix cannot
        // recompute: match the folder that exists instead.
        let prefix = format!("{}-", &name[..MAX_SLUG]);
        fs::read_dir(&projects)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&prefix))
            })?
    };
    let memory = folder.join("memory");
    memory.is_dir().then_some(memory)
}

/// Every character that is not an ASCII letter or digit becomes `-`, one per
/// UTF-16 unit as Claude Code's JavaScript counts them, so
/// `C:\Users\someone\workspace` is `C--Users-someone-workspace`.
pub fn slug(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .flat_map(|c| {
            let n = if c.is_ascii_alphanumeric() {
                0
            } else {
                c.len_utf16()
            };
            std::iter::repeat_n('-', n).chain((n == 0).then_some(c))
        })
        .collect()
}

/// Off with `CLAUDE_CODE_DISABLE_AUTO_MEMORY` set truthy or the
/// `autoMemoryEnabled: false` setting, as in Claude Code.
fn auto_memory_enabled(cwd: &Path, home: &Path) -> bool {
    let env_off = std::env::var("CLAUDE_CODE_DISABLE_AUTO_MEMORY")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true"));
    let setting = super::settings::load(cwd, home)
        .extra
        .get("autoMemoryEnabled")
        .and_then(Value::as_bool);
    !env_off && setting != Some(false)
}

/// The main checkout's root: the nearest `.git` above `cwd`, followed back
/// through a worktree's `gitdir:` file and its `commondir`.
fn canonical_git_root(cwd: &Path) -> Option<PathBuf> {
    let root = super::find_git_root(cwd)?;
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        return Some(root);
    }
    let text = fs::read_to_string(&dot_git).ok()?;
    let gitdir = root.join(text.trim().strip_prefix("gitdir:")?.trim());
    let Ok(common) = fs::read_to_string(gitdir.join("commondir")) else {
        // A submodule's `.git` file has no `commondir`: it is its own root.
        return Some(root);
    };
    let common = normalize(&gitdir.join(common.trim()));
    common.parent().map(Path::to_path_buf).or(Some(root))
}

/// Resolves `.` and `..` without touching the filesystem, so the result
/// keeps the spelling the caller gave (a canonical path would not match
/// Claude Code's slug on Windows).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// `cwd` and its ancestors, top down, without the filesystem root.
fn ancestors_top_down(cwd: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = cwd
        .ancestors()
        .filter(|d| d.parent().is_some())
        .map(Path::to_path_buf)
        .collect();
    dirs.reverse();
    dirs
}

/// A Cursor rule's `globs`, each list entry split on its commas, as
/// Cursor writes several globs on one line.
fn cursor_globs(list: &[String]) -> Vec<String> {
    list.iter()
        .flat_map(|g| g.split(','))
        .map(|g| g.trim().trim_matches('"').trim_matches('\'').to_string())
        .filter(|g| !g.is_empty())
        .collect()
}

/// Every file ending `.<ext>` under `dir`, subfolders included. A symlinked
/// or junctioned folder is followed once: each folder is visited by its
/// canonical path at most once, and never deeper than `MAX_RULES_DEPTH`, so
/// a link back to an ancestor cannot loop.
fn files_under(dir: &Path, ext: &str) -> Vec<PathBuf> {
    fn walk(
        dir: &Path,
        ext: &str,
        depth: usize,
        visited: &mut HashSet<PathBuf>,
        out: &mut Vec<PathBuf>,
    ) {
        let Ok(canon) = dir.canonicalize() else {
            return;
        };
        if depth > MAX_RULES_DEPTH || !visited.insert(canon) {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for p in paths {
            if p.is_dir() {
                walk(&p, ext, depth + 1, visited, out);
            } else if p.extension().and_then(|e| e.to_str()) == Some(ext) {
                out.push(p);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, ext, 0, &mut HashSet::new(), &mut out);
    out
}

/// Every `@path` token outside fenced code blocks and inline code spans.
fn imports(raw: &str) -> Vec<String> {
    let token = Regex::new(r"(?:^|\s)@(\S+)").unwrap();
    let span = Regex::new(r"`[^`]*`").unwrap();
    let mut fenced = false;
    let mut out = Vec::new();
    for line in raw.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        let line = span.replace_all(line, " ");
        out.extend(token.captures_iter(&line).map(|c| c[1].to_string()));
    }
    out
}

/// `@~/x` is under the home folder, an absolute path is itself, anything
/// else is relative to the importing file. A trailing punctuation mark is
/// dropped when the token as written names no file.
fn resolve_import(raw: &str, dir: &Path, home: &Path) -> Option<PathBuf> {
    let at = |s: &str| {
        if let Some(rest) = s.strip_prefix("~/") {
            home.join(rest)
        } else {
            dir.join(s)
        }
    };
    let direct = at(raw);
    if direct.is_file() {
        return Some(direct);
    }
    let trimmed = raw.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '"', '\'']);
    (trimmed != raw && !trimmed.is_empty()).then(|| at(trimmed))
}

/// A hand rolled glob, since the crate takes no glob dependency: `**`
/// matches any run of path segments, `*` any run within one segment, `?` one
/// character within a segment, and `{a,b}` either alternative (Claude Code's
/// documented `src/**/*.{ts,tsx}` rule form).
pub(crate) fn glob_matches(pattern: &str, path: &Path) -> bool {
    let path_str = path.to_string_lossy().replace('\\', "/");
    let mut regex_str = String::from("^");
    let normalized_pattern = pattern.replace('\\', "/");
    let mut chars = normalized_pattern.chars().peekable();
    let mut braces = 0usize;
    while let Some(c) = chars.next() {
        match c {
            '*' => {
                if chars.peek() == Some(&'*') {
                    chars.next();
                    // `**/` also matches no folder at all: `src/**/*.rs`
                    // takes `src/main.rs`.
                    if chars.peek() == Some(&'/') {
                        chars.next();
                        regex_str.push_str("(?:.*/)?");
                    } else {
                        regex_str.push_str(".*");
                    }
                } else {
                    regex_str.push_str("[^/]*");
                }
            }
            '?' => regex_str.push_str("[^/]"),
            '{' => {
                braces += 1;
                regex_str.push_str("(?:");
            }
            '}' if braces > 0 => {
                braces -= 1;
                regex_str.push(')');
            }
            ',' if braces > 0 => regex_str.push('|'),
            '.' | '+' | '(' | ')' | '^' | '$' | '|' | '[' | ']' | '}' => {
                regex_str.push('\\');
                regex_str.push(c);
            }
            other => regex_str.push(other),
        }
    }
    regex_str.push('$');
    Regex::new(&regex_str)
        .map(|re| re.is_match(&path_str) || re.is_match(path_str.trim_start_matches("./")))
        .unwrap_or(false)
}

/// Wraps a session's tools so the instruction files of a folder below the
/// cwd reach the model the first time the loop reads or edits a file under
/// it, as Claude Code's nested memory does: CLAUDE.md, CLAUDE.local.md and
/// unconditional rules of every folder from the cwd down to the file, plus
/// any `paths` rule the file matches. They come back through `reminders`,
/// which the loop sends as `<system-reminder>` blocks after the tool
/// result. Also serves `read_file` on an absolute path inside the project's
/// auto memory folder, so a topic file `MEMORY.md` links to can be opened.
pub struct Nested<H: ToolHandler> {
    inner: H,
    cwd: PathBuf,
    home: PathBuf,
    memory: Option<PathBuf>,
    loaded: Mutex<Collector>,
    /// Successful reads and edits since the last drain, with their place in
    /// the batch: `reminders` walks them in call order, so which folder's
    /// CLAUDE.md goes with which call never depends on thread timing.
    touched: Mutex<Vec<(usize, String, Value)>>,
}

impl<H: ToolHandler> Nested<H> {
    /// `already` is every file the session has in front of the model
    /// already: `Instructions::files` from `load`, plus the files named in
    /// the reminders it was sent since its last compaction
    /// (`section_file`).
    pub fn new(inner: H, cwd: &Path, home: &Path, already: &[PathBuf]) -> Nested<H> {
        let mut loaded = Collector::new(cwd, home);
        loaded.seen = already
            .iter()
            .filter_map(|p| p.canonicalize().ok())
            .collect();
        Nested {
            inner,
            cwd: cwd.to_path_buf(),
            home: home.to_path_buf(),
            memory: memory_dir(cwd, home),
            loaded: Mutex::new(loaded),
            touched: Mutex::default(),
        }
    }

    /// Queues the instruction files a successful `read_file` or
    /// `apply_patch` call brings into view.
    fn observe(&self, loaded: &mut Collector, name: &str, args: &Value) {
        for rel in touched_paths(name, args) {
            let file = normalize(&self.cwd.join(rel));
            let Ok(below) = file.strip_prefix(&self.cwd) else {
                continue;
            };
            let mut dir = self.cwd.clone();
            let mut folders = Vec::new();
            if let Some(parent) = below.parent() {
                for part in parent.components() {
                    dir.push(part);
                    folders.push(dir.clone());
                }
            }
            // Never an AGENTS.md here: Claude Code reads none, and Codex
            // reads it only from the git root to the cwd.
            for folder in &folders {
                loaded.folder(folder, &self.home, false);
            }
            let user_rules = self.home.join(".claude").join("rules");
            loaded.rules(&user_rules, Kind::User, Some(&file));
            for folder in ancestors_top_down(&self.cwd).iter().chain(&folders) {
                for rules in [".claude", ".cursor"] {
                    loaded.rules(
                        &folder.join(rules).join("rules"),
                        Kind::Project,
                        Some(&file),
                    );
                }
            }
        }
    }

    fn read_memory(&self, args: &Value) -> Option<ToolOutcome> {
        let memory = self.memory.as_ref()?;
        let path = Path::new(args.get("path")?.as_str()?);
        if !path.is_absolute() {
            return None;
        }
        // The folder as the model spelled it, else as the file system names
        // it: on Windows a model may write another drive-letter case or `/`
        // separators. `read_file`'s own resolve still confines the read.
        let rel = match path.strip_prefix(memory) {
            Ok(rel) => rel.to_path_buf(),
            Err(_) => {
                let parent = std::fs::canonicalize(path.parent()?).ok()?;
                let base = std::fs::canonicalize(memory).ok()?;
                parent.strip_prefix(&base).ok()?.join(path.file_name()?)
            }
        };
        let mut args = args.clone();
        args["path"] = json!(rel.to_string_lossy());
        Some(crate::tools::read_file::call(memory, &args))
    }
}

impl<H: ToolHandler> ToolHandler for Nested<H> {
    fn specs(&self) -> Vec<ToolSpec> {
        self.inner.specs()
    }

    fn call(&self, name: &str, args: &Value) -> ToolOutcome {
        if name == "read_file"
            && let Some(outcome) = self.read_memory(args)
        {
            return outcome;
        }
        let outcome = self.inner.call(name, args);
        if matches!(outcome, ToolOutcome::Ok(_)) {
            let index = crate::model::call_site().map_or(0, |s| s.index);
            self.touched
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push((index, name.to_string(), args.clone()));
        }
        outcome
    }

    fn reminders(&self) -> Vec<String> {
        let mut touched =
            std::mem::take(&mut *self.touched.lock().unwrap_or_else(|p| p.into_inner()));
        touched.sort_by_key(|(index, _, _)| *index);
        let mut loaded = self.loaded.lock().unwrap_or_else(|p| p.into_inner());
        for (_, name, args) in &touched {
            self.observe(&mut loaded, name, args);
        }
        let mut out: Vec<String> = std::mem::take(&mut loaded.sections);
        out.extend(self.inner.reminders());
        out
    }

    fn compacted(&self) -> Vec<String> {
        self.inner.compacted()
    }
}

/// The files a call reads or writes, as the model named them.
fn touched_paths(name: &str, args: &Value) -> Vec<String> {
    match name {
        "read_file" => args
            .get("path")
            .and_then(Value::as_str)
            .map(str::to_string)
            .into_iter()
            .collect(),
        "apply_patch" => args
            .get("patch")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                [
                    "*** Add File: ",
                    "*** Update File: ",
                    "*** Delete File: ",
                    "*** Move to: ",
                ]
                .iter()
                .find_map(|p| line.strip_prefix(p))
            })
            .map(|p| p.trim().to_string())
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn instructions_load_top_down_with_home_first_and_local_last() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        write(&home.path().join(".claude/CLAUDE.md"), "home rule");
        fs::create_dir_all(repo.path().join(".git")).unwrap();
        write(&repo.path().join("CLAUDE.md"), "root rule");
        write(&repo.path().join("sub/CLAUDE.md"), "sub rule");
        let cwd = repo.path().join("sub");
        write(&cwd.join("CLAUDE.local.md"), "local rule");

        let result = load(&cwd, home.path());

        let home_pos = result.text.find("home rule").unwrap();
        let root_pos = result.text.find("root rule").unwrap();
        let sub_pos = result.text.find("sub rule").unwrap();
        let local_pos = result.text.find("local rule").unwrap();
        assert!(home_pos < root_pos && root_pos < sub_pos && sub_pos < local_pos);
        assert_eq!(result.files.len(), 4);
    }

    #[test]
    fn an_at_path_import_loads_relative_to_its_own_file() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        fs::create_dir_all(repo.path().join(".git")).unwrap();
        write(
            &repo.path().join("CLAUDE.md"),
            "root text @docs/extra.md end",
        );
        write(&repo.path().join("docs/extra.md"), "imported text");

        let result = load(repo.path(), home.path());

        assert!(result.text.contains("imported text"));
        assert!(result.files.iter().any(|f| f.ends_with("extra.md")));
    }

    #[test]
    fn a_file_imported_twice_is_only_loaded_once() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        fs::create_dir_all(repo.path().join(".git")).unwrap();
        write(
            &repo.path().join("CLAUDE.md"),
            "@shared.md and again @shared.md",
        );
        write(&repo.path().join("shared.md"), "shared text");

        let result = load(repo.path(), home.path());

        assert_eq!(result.text.matches("shared text").count(), 1);
    }

    #[test]
    fn an_import_inside_code_or_ending_a_sentence_is_handled_as_claude_code_does() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        fs::create_dir_all(repo.path().join(".git")).unwrap();
        write(
            &repo.path().join("CLAUDE.md"),
            "Read @a.md. Not `@b.md` nor\n```\n@c.md\n```\n",
        );
        for n in ["a", "b", "c"] {
            write(&repo.path().join(format!("{n}.md")), &format!("FILE-{n}"));
        }

        let text = load(repo.path(), home.path()).text;

        assert!(text.contains("FILE-a"));
        assert!(
            !text.contains("FILE-b") && !text.contains("FILE-c"),
            "{text}"
        );
    }

    #[test]
    fn agents_md_loads_from_the_git_root_down_only_where_no_claude_md_exists_above() {
        // The repository under home, as it usually is, so home's own
        // `.claude/CLAUDE.md` is also an ancestor's `.claude/CLAUDE.md`.
        let home = tempfile::tempdir().unwrap();
        let repo = home.path().join("code").join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        write(&repo.join("AGENTS.md"), "ROOT-AGENTS");
        write(&repo.join("codex/AGENTS.md"), "CODEX-AGENTS");
        let cwd = repo.join("codex");

        write(&home.path().join(".claude/CLAUDE.md"), "USER-GLOBAL");
        let bare = load(&cwd, home.path());
        assert!(
            bare.text.contains("ROOT-AGENTS") && bare.text.contains("CODEX-AGENTS"),
            "{}",
            bare.text
        );
        // The part the `claude` CLI never loads, named apart.
        assert!(
            bare.agents_md.contains("ROOT-AGENTS") && bare.agents_md.contains("CODEX-AGENTS"),
            "{}",
            bare.agents_md
        );
        assert!(
            !bare.agents_md.contains("USER-GLOBAL"),
            "{}",
            bare.agents_md
        );

        write(&repo.join("CLAUDE.md"), "claude");
        let claude = load(&cwd, home.path());
        assert!(!claude.text.contains("AGENTS"), "{}", claude.text);
        assert!(claude.agents_md.is_empty());
    }

    #[test]
    fn a_rules_file_without_paths_loads_up_front_and_one_with_paths_waits() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        fs::create_dir_all(repo.path().join(".git")).unwrap();
        write(
            &repo.path().join(".claude/rules/rust.md"),
            "---\npaths: [\"src/**/*.rs\"]\n---\nrust rule body",
        );
        write(
            &repo.path().join(".claude/rules/style/always.md"),
            "always rule body",
        );

        let up_front = load(repo.path(), home.path()).text;
        assert!(up_front.contains("always rule body"));
        assert!(!up_front.contains("rust rule body"));
    }

    /// A Cursor rule with `alwaysApply` loads
    /// up front, one with `globs` (one line, comma split) on the first read
    /// of a file it matches, and one with neither never loads.
    #[test]
    fn cursor_rules_load_always_up_front_and_globs_on_first_touch() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        fs::create_dir_all(repo.path().join(".git")).unwrap();
        write(
            &repo.path().join(".cursor/rules/always.mdc"),
            "---\ndescription: house style\nalwaysApply: true\nglobs: nothing/**\n---\nALWAYS-MDC",
        );
        write(
            &repo.path().join(".cursor/rules/lang/rust.mdc"),
            "---\nglobs: src/**/*.rs, build.rs\nalwaysApply: false\n---\nRUST-MDC",
        );
        write(
            &repo.path().join(".cursor/rules/asked.mdc"),
            "---\ndescription: only when asked\n---\nASKED-MDC",
        );
        write(&repo.path().join(".cursor/rules/plain.md"), "NOT-MDC");

        let loaded = load(repo.path(), home.path());
        assert!(loaded.text.contains("ALWAYS-MDC"), "{}", loaded.text);
        for absent in ["RUST-MDC", "ASKED-MDC", "NOT-MDC"] {
            assert!(!loaded.text.contains(absent), "{absent}");
        }
        let nested = Nested::new(Reads, repo.path(), home.path(), &loaded.files);
        nested.call("read_file", &json!({"path": "src/lib.rs"}));
        let touched = nested.reminders().join("\n");
        assert!(touched.contains("RUST-MDC"), "{touched}");
        assert!(!touched.contains("ASKED-MDC"), "{touched}");
        nested.call("read_file", &json!({"path": "build.rs"}));
        assert!(nested.reminders().is_empty(), "loaded once");
    }

    #[test]
    fn slug_turns_every_non_alphanumeric_utf16_unit_into_a_dash() {
        assert_eq!(slug(Path::new("/home/a.b")), "-home-a-b");
        assert_eq!(slug(Path::new("/x/\u{1F600}")), "-x---");
    }

    #[test]
    fn a_long_project_name_finds_its_hashed_folder() {
        let home = tempfile::tempdir().unwrap();
        let cwd = PathBuf::from(format!("/{}", "a".repeat(250)));
        let name = slug(&cwd);
        let folder = home
            .path()
            .join(".claude/projects")
            .join(format!("{}-k3x9", &name[..MAX_SLUG]));
        fs::create_dir_all(folder.join("memory")).unwrap();

        assert_eq!(memory_dir(&cwd, home.path()), Some(folder.join("memory")));
    }

    struct Reads;

    impl ToolHandler for Reads {
        fn specs(&self) -> Vec<ToolSpec> {
            Vec::new()
        }

        fn call(&self, _name: &str, _args: &Value) -> ToolOutcome {
            ToolOutcome::Ok(json!("ok"))
        }
    }

    #[test]
    fn a_folder_below_the_cwd_loads_once_on_the_first_read_under_it() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        fs::create_dir_all(repo.path().join(".git")).unwrap();
        write(&repo.path().join("CLAUDE.md"), "ROOT");
        write(&repo.path().join("app/CLAUDE.md"), "APP-RULES");
        write(&repo.path().join("app/ui/CLAUDE.local.md"), "UI-LOCAL");
        write(
            &repo.path().join(".claude/rules/ts.md"),
            "---\npaths: [\"app/**/*.ts\"]\n---\nTS-RULE",
        );
        let already = load(repo.path(), home.path()).files;
        let nested = Nested::new(Reads, repo.path(), home.path(), &already);

        nested.call("read_file", &json!({"path": "script.py"}));
        let unrelated = nested.reminders();
        nested.call("read_file", &json!({"path": "app/ui/main.ts"}));
        let first = nested.reminders().join("\n");
        nested.call("read_file", &json!({"path": "app/ui/other.ts"}));
        let second = nested.reminders();

        for mark in ["APP-RULES", "UI-LOCAL", "TS-RULE"] {
            assert!(first.contains(mark), "{mark}: {first}");
        }
        assert!(!first.contains("ROOT"), "{first}");
        assert!(second.is_empty(), "{second:?}");
        assert!(unrelated.is_empty(), "{unrelated:?}");
    }

    #[test]
    fn an_absolute_read_inside_the_memory_folder_is_served() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        fs::create_dir_all(repo.path().join(".git")).unwrap();
        let memory = home
            .path()
            .join(".claude/projects")
            .join(slug(repo.path()))
            .join("memory");
        write(&memory.join("topic.md"), "TOPIC-BODY");
        let nested = Nested::new(Reads, repo.path(), home.path(), &[]);

        let outcome = nested.call(
            "read_file",
            &json!({"path": memory.join("topic.md").to_string_lossy()}),
        );

        match outcome {
            ToolOutcome::Ok(v) => assert_eq!(v["content"], "TOPIC-BODY"),
            other => panic!("{other:?}"),
        }
    }

    /// The same read spelled another way than the folder's own path: on
    /// Windows in lower case with `/` separators, elsewhere through a
    /// symlink to the home.
    #[test]
    fn an_absolute_read_of_the_memory_folder_spelled_another_way_is_served() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        fs::create_dir_all(repo.path().join(".git")).unwrap();
        let rel = Path::new(".claude/projects")
            .join(slug(repo.path()))
            .join("memory/topic.md");
        write(&home.path().join(&rel), "TOPIC-BODY");
        let nested = Nested::new(Reads, repo.path(), home.path(), &[]);
        #[cfg(windows)]
        let spelled = home
            .path()
            .join(&rel)
            .to_string_lossy()
            .to_lowercase()
            .replace('\\', "/");
        #[cfg(not(windows))]
        let (_links, spelled) = {
            let links = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(home.path(), links.path().join("home")).unwrap();
            let spelled = links.path().join("home").join(&rel);
            (links, spelled.to_string_lossy().into_owned())
        };

        let outcome = nested.call("read_file", &json!({ "path": spelled }));

        match outcome {
            ToolOutcome::Ok(v) => assert_eq!(v["content"], "TOPIC-BODY"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_brace_glob_matches_either_alternative() {
        let glob = "src/**/*.{ts,tsx}";
        assert!(glob_matches(glob, Path::new("src/app/a.ts")));
        assert!(glob_matches(glob, Path::new("src/a.tsx")));
        assert!(!glob_matches(glob, Path::new("src/a.js")));
    }

    #[test]
    fn a_question_mark_matches_one_character_within_a_segment() {
        assert!(glob_matches("a?.ts", Path::new("ab.ts")));
        assert!(!glob_matches("a?.ts", Path::new("a.ts")));
        assert!(!glob_matches("a?.ts", Path::new("abc.ts")));
        assert!(!glob_matches("a?b", Path::new("a/b")));
    }
}

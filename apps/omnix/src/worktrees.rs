//! Worktree sessions (`docs/omnix.md` 4.10 and
//! 4.16): a session, or a child agent, that works in a git worktree of its
//! own, so parallel sessions never edit one tree, then brings its branch
//! back onto the branch it started from. The ideas are Claude Code's
//! `isolation: worktree` and `--worktree`, Cursor's `/worktree`,
//! `/apply-worktree` and `/best-of-n`
//! (cursor.com/docs/configuration/worktrees) and Hermes' per child
//! worktree (`tools/delegate_tool_child_run.py`'s
//! `_create_isolated_worktree`); the code is Omnix's own.
//!
//! A worktree lives at `<repo>/.omnix/worktrees/<id>` on the branch
//! `omnix/<id>`, `<repo>` the main checkout, the folder ignored through the
//! repository's own `info/exclude` so the base never reads dirty. Its
//! description, `{path, branch, base, base_commit, repo}`, is on the
//! session's `session` item; whether it was applied is in the run folder's
//! `flags.json` (`goals::flags`), never a log item. Nothing here forces or
//! resets: an apply that would conflict is refused before any write.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use omnix::log;
use serde_json::{Value, json};

use crate::goals::flags;
use crate::serve::{ServeState, SimpleResponse};
use crate::session::Sessions;

/// The folder under the main checkout that holds every worktree.
pub const FOLDER: &str = ".omnix";

/// The line `info/exclude` gains once, so git never lists the folder.
const EXCLUDE_LINE: &str = "/.omnix/";

/// A refused worktree action: the HTTP status and its `{error, ...}` body.
#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
    pub status: u16,
    pub body: Value,
}

impl Refusal {
    fn new(status: u16, error: impl Into<String>) -> Refusal {
        Refusal {
            status,
            body: json!({"error": error.into()}),
        }
    }

    fn refused(error: impl Into<String>, refused: &str) -> Refusal {
        Refusal {
            status: 409,
            body: json!({"error": error.into(), "refused": refused}),
        }
    }

    /// The sentence alone, for a tool error.
    pub fn sentence(&self) -> String {
        self.body["error"].as_str().unwrap_or_default().to_string()
    }
}

/// A worktree made for a new session: the session's `cwd` in it and the
/// `session` item's `worktree` value.
#[derive(Debug, Clone)]
pub struct Created {
    pub cwd: PathBuf,
    pub info: Value,
}

/// What one git call answered: whether it succeeded, its stdout and
/// stderr, trimmed.
struct Out {
    ok: bool,
    stdout: String,
    stderr: String,
}

impl Out {
    /// Git's own last line, the reason a failure shows.
    fn last_line(&self) -> String {
        self.stderr
            .lines()
            .chain(self.stdout.lines())
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("git failed with no message")
            .trim()
            .to_string()
    }
}

/// Runs git in `dir`, hidden, never asking on a terminal, `input` on its
/// stdin (none: an empty one), its output as bytes. The identity is the
/// repository's own: a commit made here is the user's.
fn run_raw(
    dir: &Path,
    args: &[&str],
    input: Option<&[u8]>,
) -> std::io::Result<std::process::Output> {
    let mut child = omnix::process::command("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let (Some(bytes), Some(mut stdin)) = (input, child.stdin.take()) {
        // A git that stops reading early says why on stderr.
        let _ = stdin.write_all(bytes);
    }
    child.wait_with_output()
}

/// `run_raw` with no input, its output as text, trimmed.
fn run(dir: &Path, args: &[&str]) -> Out {
    match run_raw(dir, args, None) {
        Ok(o) => Out {
            ok: o.status.success(),
            stdout: String::from_utf8_lossy(&o.stdout).trim().to_string(),
            stderr: String::from_utf8_lossy(&o.stderr).trim().to_string(),
        },
        Err(e) => Out {
            ok: false,
            stdout: String::new(),
            stderr: format!("git could not start: {e}"),
        },
    }
}

/// `run`'s stdout, or git's last line as the error.
fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = run(dir, args);
    if out.ok {
        Ok(out.stdout)
    } else {
        Err(out.last_line())
    }
}

/// A path git printed, in this platform's own spelling (git on Windows
/// prints `C:/x/y`), so a session's `cwd` reads as the rest of the server's.
fn native(path: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(path.replace('/', "\\"))
    } else {
        PathBuf::from(path)
    }
}

/// Makes the worktree for session `id` from the checkout at `cwd`:
/// `git worktree add -b omnix/<id> <repo>/.omnix/worktrees/<id> HEAD`, the
/// folder excluded once in the repository's `info/exclude`. The session's
/// `cwd` is the same subfolder of the worktree that `cwd` is of its
/// checkout. A child of a worktree session branches from its parent's
/// branch, since its parent's worktree is its `cwd`.
pub fn create(cwd: &Path, id: &str) -> Result<Created, Refusal> {
    let shown = cwd.display().to_string();
    if !cwd.is_dir() || !run(cwd, &["rev-parse", "--show-toplevel"]).ok {
        return Err(Refusal::new(
            400,
            format!(
                "{shown} is not inside a git repository, so a session there cannot have a worktree"
            ),
        ));
    }
    let prefix = git(cwd, &["rev-parse", "--show-prefix"]).unwrap_or_default();
    let Ok(base) = git(cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"]) else {
        return Err(Refusal::new(
            400,
            format!(
                "the checkout at {shown} has no branch (its HEAD is detached), so a worktree session has nothing to apply back to; check out a branch first"
            ),
        ));
    };
    let Ok(base_commit) = git(cwd, &["rev-parse", "--verify", "--quiet", "HEAD"]) else {
        return Err(Refusal::new(
            400,
            format!(
                "the repository at {shown} has no commit yet, so a worktree has nothing to start from"
            ),
        ));
    };
    let common = git(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .map_err(|e| Refusal::new(500, format!("git rev-parse failed: {e}")))?;
    let common = native(&common);
    // The main checkout is the first one `git worktree list` names: a
    // submodule's own folder too, whose common folder sits under the
    // superproject's `.git/modules`.
    let repo = git(cwd, &["worktree", "list", "--porcelain"])
        .ok()
        .and_then(|l| {
            l.lines()
                .next()
                .and_then(|first| first.strip_prefix("worktree "))
                .map(native)
        })
        .ok_or_else(|| Refusal::new(500, "git worktree list named no checkout"))?;
    exclude_once(&common).map_err(|e| {
        Refusal::new(
            500,
            format!(
                "could not write {}: {e}",
                common.join("info").join("exclude").display()
            ),
        )
    })?;
    let path = repo.join(FOLDER).join("worktrees").join(id);
    let branch = format!("omnix/{id}");
    let path_text = path.to_string_lossy().to_string();
    git(
        cwd,
        &["worktree", "add", "-q", "-b", &branch, &path_text, "HEAD"],
    )
    .map_err(|e| Refusal::new(500, format!("git worktree add failed: {e}")))?;
    let session_cwd = prefix
        .split('/')
        .filter(|p| !p.is_empty())
        .fold(path.clone(), |at, part| at.join(part));
    Ok(Created {
        cwd: session_cwd,
        info: json!({
            "path": path_text,
            "branch": branch,
            "base": base,
            "base_commit": base_commit,
            "repo": repo.to_string_lossy(),
        }),
    })
}

/// Adds `/.omnix/` to `<common>/info/exclude` unless a line already says
/// it, so the folder never shows as untracked in any checkout. One writer
/// at a time, so two sessions made at once add one line.
fn exclude_once(common: &Path) -> std::io::Result<()> {
    static WRITE: Mutex<()> = Mutex::new(());
    let _held = WRITE.lock().unwrap_or_else(|p| p.into_inner());
    let info = common.join("info");
    let file = info.join("exclude");
    let now = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    if now.lines().any(|l| l.trim() == EXCLUDE_LINE) {
        return Ok(());
    }
    std::fs::create_dir_all(&info)?;
    let mut text = now;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(EXCLUDE_LINE);
    text.push('\n');
    std::fs::write(file, text)
}

/// A session's worktree as its `session` item describes it.
#[derive(Debug, Clone, PartialEq)]
pub struct Info {
    pub path: PathBuf,
    pub branch: String,
    pub base: String,
    pub base_commit: String,
    pub repo: PathBuf,
}

impl Info {
    pub fn of(session: &Value) -> Option<Info> {
        let w = session.get("worktree")?;
        let text = |key: &str| w.get(key).and_then(Value::as_str).map(str::to_string);
        Some(Info {
            path: PathBuf::from(text("path")?),
            branch: text("branch")?,
            base: text("base")?,
            base_commit: text("base_commit")?,
            repo: PathBuf::from(text("repo")?),
        })
    }

    /// The worktree of the session in `dir`, from its `session` item.
    pub fn read(dir: &Path) -> Option<Info> {
        log::read_session(dir)
            .ok()
            .flatten()
            .as_ref()
            .and_then(Info::of)
    }
}

/// What a worktree changed against its `base_commit`, committed,
/// uncommitted and untracked alike: the paths, sorted, and the lines added
/// and removed (`git diff --numstat`, a rename read as a delete and an
/// add; an untracked file's lines all added, a binary file or one past
/// `COUNTED_MAX` counting none).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Changes {
    pub files: Vec<String>,
    pub added: u64,
    pub removed: u64,
}

/// NUL ended entries (`git ... -z`) as text, never quoted.
fn nul_list(out: &[u8]) -> Vec<String> {
    out.split(|b| *b == 0)
        .filter(|e| !e.is_empty())
        .map(|e| String::from_utf8_lossy(e).into_owned())
        .collect()
}

/// The largest untracked file whose lines are counted.
const COUNTED_MAX: u64 = 8 << 20;

/// `git`'s NUL separated output in `dir`, each entry as text (`-z`, so a
/// path is never quoted or escaped); empty on a failure.
fn entries(dir: &Path, args: &[&str]) -> Vec<String> {
    run_raw(dir, args, None)
        .ok()
        .filter(|o| o.status.success())
        .map(|o| nul_list(&o.stdout))
        .unwrap_or_default()
}

/// The lines of a text file, read in pieces; `None` for a binary file
/// (a NUL in it), one past `COUNTED_MAX` or one that cannot be read.
fn count_lines(path: &Path) -> Option<u64> {
    let file = std::fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > COUNTED_MAX {
        return None;
    }
    let mut reader = std::io::BufReader::new(file);
    let (mut lines, mut last) = (0u64, b'\n');
    loop {
        let piece = reader.fill_buf().ok()?;
        if piece.is_empty() {
            break;
        }
        if piece.contains(&0) {
            return None;
        }
        lines += piece.iter().filter(|b| **b == b'\n').count() as u64;
        last = piece[piece.len() - 1];
        let n = piece.len();
        reader.consume(n);
    }
    Some(lines + u64::from(last != b'\n'))
}

pub fn changes(info: &Info) -> Changes {
    let mut out = Changes::default();
    // `--numstat -z` writes `added TAB removed TAB path` then a NUL.
    let numstat = entries(
        &info.path,
        &["diff", "--numstat", "-z", "--no-renames", &info.base_commit],
    );
    for entry in numstat {
        let mut parts = entry.splitn(3, '\t');
        let (Some(a), Some(r), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        out.added += a.parse::<u64>().unwrap_or(0);
        out.removed += r.parse::<u64>().unwrap_or(0);
        out.files.push(path.to_string());
    }
    let untracked = entries(
        &info.path,
        &["ls-files", "-z", "--others", "--exclude-standard"],
    );
    for path in untracked {
        out.added += count_lines(&info.path.join(&path)).unwrap_or(0);
        out.files.push(path);
    }
    out.files.sort();
    out.files.dedup();
    out
}

/// The apply modes, `merge` first as the default.
pub const MODES: [&str; 3] = ["merge", "squash", "patch"];

/// A session `apply` holds (`Sessions::hold`), released when this drops,
/// so no turn starts while the apply runs.
struct Held<'a>(&'a Sessions, &'a str);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.release(self.1);
    }
}

/// `POST /sessions/{id}/worktree/apply` past its body: commits the
/// worktree's own changes on its branch, checks the base checkout is
/// clean and the two merge cleanly, then brings the branch onto `base` in
/// `mode`, and keeps `{mode, at, commit, tip}` in the session's flags,
/// `tip` the branch's commit applied.
pub fn apply(sessions: &Sessions, home: &Path, id: &str, mode: &str) -> Result<Value, Refusal> {
    let dir = home.join("runs").join(id);
    let Some(info) = Info::read(&dir) else {
        return Err(Refusal::refused("this session has no worktree", "none"));
    };
    // An idle compaction pass holding the session gives way.
    crate::serve::cancel_idle_pass(sessions, id);
    if sessions.hold(id).is_err() {
        return Err(Refusal::refused(
            "the session is running or waiting on a decision; apply once it ends",
            "busy",
        ));
    }
    let _held = Held(sessions, id);
    let title = std::fs::read_to_string(dir.join("title"))
        .ok()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| format!("Omnix session {id}"));
    let base_path = checkout_of(&info).ok_or_else(|| {
        Refusal::refused(
            format!(
                "no checkout has {} checked out, so there is nothing to apply onto",
                info.base
            ),
            "base",
        )
    })?;
    let dirty = git(
        &base_path,
        &["status", "--porcelain", "--untracked-files=no"],
    )
    .map_err(|e| Refusal::new(500, format!("git status failed: {e}")))?;
    if !dirty.is_empty() {
        return Err(Refusal::refused(
            format!(
                "{} has uncommitted changes to tracked files; commit or stash them, then apply again",
                base_path.display()
            ),
            "dirty",
        ));
    }
    // The base is checked before the worktree's own work is committed, so
    // a refusal for the base writes nothing anywhere; a conflict found
    // after it leaves that commit on the session's branch and the base as
    // it was.
    commit_pending(&info, &title)?;
    let tip = git(&info.path, &["rev-parse", "HEAD"])
        .map_err(|e| Refusal::new(500, format!("git rev-parse failed in the worktree: {e}")))?;
    let merge_base = git(&base_path, &["merge-base", &info.base, &info.branch])
        .map_err(|e| Refusal::new(500, format!("git merge-base failed: {e}")))?;
    let listed = run_raw(
        &base_path,
        &["diff", "--name-only", "-z", &merge_base, &info.branch],
        None,
    )
    .ok()
    .filter(|o| o.status.success())
    .ok_or_else(|| Refusal::new(500, "git diff failed"))?;
    let files = nul_list(&listed.stdout);
    if files.is_empty() {
        return Err(Refusal::refused(
            format!("{} holds no change against {}", info.branch, info.base),
            "empty",
        ));
    }
    let check = run_raw(
        &base_path,
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            &info.base,
            &info.branch,
        ],
        None,
    )
    .map_err(|e| Refusal::new(500, format!("git merge-tree could not start: {e}")))?;
    match check.status.code() {
        Some(0) => {}
        Some(1) => {
            // The merged tree's id, then each conflicted path, each ended
            // by a NUL.
            let mut conflicted: Vec<String> = nul_list(&check.stdout).into_iter().skip(1).collect();
            conflicted.dedup();
            let mut refusal = Refusal::refused(
                format!(
                    "applying {} onto {} conflicts in {}; {} was not changed",
                    info.branch,
                    info.base,
                    conflicted.join(", "),
                    info.base
                ),
                "conflict",
            );
            refusal.body["files"] = json!(conflicted);
            return Err(refusal);
        }
        _ => {
            let why = String::from_utf8_lossy(&check.stderr).trim().to_string();
            return Err(Refusal::new(500, format!("git merge-tree failed: {why}")));
        }
    }
    let commit = match mode {
        "merge" => {
            let out = run(&base_path, &["merge", "--no-ff", "--no-edit", &info.branch]);
            if !out.ok {
                let _ = run(&base_path, &["merge", "--abort"]);
                return Err(Refusal::new(
                    500,
                    format!("git merge failed: {}", out.last_line()),
                ));
            }
            git(&base_path, &["rev-parse", "HEAD"]).ok()
        }
        "squash" => {
            // A squash that cannot commit (a hook refused it) takes its
            // staged work back: the base was clean, so `reset --merge`
            // touches only what the squash staged.
            let undo = |what: &str, e: String| {
                let _ = run(&base_path, &["reset", "-q", "--merge"]);
                Refusal::new(
                    500,
                    format!("{what} failed: {e}; {} was not changed", info.base),
                )
            };
            // The undo takes back the whole index, so the index must hold
            // nothing but HEAD right before the squash: work staged since
            // the dirty check is refused, never dropped.
            let index = git(&base_path, &["write-tree"]);
            let head = git(&base_path, &["rev-parse", "HEAD^{tree}"]);
            if index.is_err() || index != head {
                return Err(Refusal::refused(
                    format!(
                        "{} has staged changes; commit or unstage them, then apply again",
                        base_path.display()
                    ),
                    "dirty",
                ));
            }
            git(&base_path, &["merge", "--squash", &info.branch])
                .map_err(|e| undo("git merge --squash", e))?;
            let message = format!("{title} ({})", info.branch);
            git(&base_path, &["commit", "-q", "-m", &message])
                .map_err(|e| undo("git commit", e))?;
            git(&base_path, &["rev-parse", "HEAD"]).ok()
        }
        _ => {
            apply_patch_text(
                &base_path,
                &patch_bytes(&base_path, &merge_base, &info.branch)?,
            )?;
            None
        }
    };
    let applied = json!({"mode": mode, "at": now_secs(), "commit": commit, "tip": tip});
    let kept = flags::update(&dir, |f| {
        f.insert("worktree_applied".into(), applied.clone());
    });
    sessions.notify(id);
    let mut answer = json!({
        "mode": mode,
        "base": info.base,
        "branch": info.branch,
        "commit": commit,
        "files": files,
    });
    // The apply landed: a flags file that cannot be written says so, and
    // a delete then keeps the worktree unless it is discarded.
    if let Err(e) = kept {
        answer["warning"] = json!(format!(
            "applied, but flags.json could not keep it ({e}), so a delete keeps the worktree unless it is discarded"
        ));
    }
    Ok(answer)
}

/// The branch's whole diff against `merge_base`, as bytes (a binary
/// file's patch included).
fn patch_bytes(base_path: &Path, merge_base: &str, branch: &str) -> Result<Vec<u8>, Refusal> {
    let out = run_raw(base_path, &["diff", "--binary", merge_base, branch], None)
        .map_err(|e| Refusal::new(500, format!("git diff could not start: {e}")))?;
    if !out.status.success() {
        return Err(Refusal::new(500, "git diff failed"));
    }
    Ok(out.stdout)
}

/// `git apply` of `patch` in `base_path`, all or nothing, fed on stdin.
fn apply_patch_text(base_path: &Path, patch: &[u8]) -> Result<(), Refusal> {
    let out = run_raw(base_path, &["apply", "-"], Some(patch))
        .map_err(|e| Refusal::new(500, format!("git apply could not start: {e}")))?;
    if out.status.success() {
        Ok(())
    } else {
        let text = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(Refusal::refused(
            format!("the patch does not apply cleanly: {text}; nothing was changed"),
            "conflict",
        ))
    }
}

/// Commits whatever the worktree holds uncommitted, untracked files
/// included, on its branch, under the repository's own author.
fn commit_pending(info: &Info, title: &str) -> Result<(), Refusal> {
    let status = git(&info.path, &["status", "--porcelain"])
        .map_err(|e| Refusal::new(500, format!("git status failed in the worktree: {e}")))?;
    if status.is_empty() {
        return Ok(());
    }
    git(&info.path, &["add", "-A"])
        .map_err(|e| Refusal::new(500, format!("git add failed in the worktree: {e}")))?;
    git(&info.path, &["commit", "-q", "-m", title]).map_err(|e| {
        Refusal::new(
            500,
            format!("committing the worktree's changes failed: {e}"),
        )
    })?;
    Ok(())
}

/// The checkout that has `info.base` checked out (`git worktree list
/// --Porcelain`), the main checkout or another worktree (a parent
/// session's, for a child).
fn checkout_of(info: &Info) -> Option<PathBuf> {
    let listing = git(&info.repo, &["worktree", "list", "--porcelain"]).ok()?;
    let wanted = format!("branch refs/heads/{}", info.base);
    let mut path = None;
    for line in listing.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(native(p));
        } else if line == wanted {
            return path;
        }
    }
    None
}

/// Removes a worktree and its branch, run in the main checkout: `git
/// worktree remove --force` (the user discarded it, or its work was
/// applied), then `git branch -D`.
pub fn remove(info: &Info) -> Result<(), String> {
    let path = info.path.to_string_lossy().to_string();
    if info.path.exists() {
        git(&info.repo, &["worktree", "remove", "--force", &path])?;
    } else {
        let _ = git(&info.repo, &["worktree", "prune"]);
    }
    git(&info.repo, &["branch", "-D", &info.branch]).map(|_| ())
}

/// What a delete does with a worktree of one of the sessions it removes:
/// gone when its apply still holds all of it (`still_applied`) or `discard`
/// holds, else kept and listed. `found` is each deleted session's id and
/// worktree, read before its folder went.
pub fn after_delete(found: Vec<(String, Info, bool)>, discard: bool) -> Vec<Value> {
    let mut kept = Vec::new();
    for (id, info, applied) in found {
        let gone = (applied || discard) && remove(&info).is_ok();
        if !gone {
            kept.push(json!({
                "id": id,
                "path": info.path.to_string_lossy(),
                "branch": info.branch,
            }));
        }
    }
    kept
}

/// Each of `ids` whose session has a worktree, with whether its apply
/// still holds all of it: what `after_delete` needs, read while the
/// folders are there.
pub fn of_sessions(home: &Path, ids: &[String]) -> Vec<(String, Info, bool)> {
    ids.iter()
        .filter_map(|id| {
            let dir = home.join("runs").join(id);
            let info = Info::read(&dir)?;
            let applied = flags::read(&dir)
                .get("worktree_applied")
                .is_some_and(|a| still_applied(&info, a));
            Some((id.clone(), info, applied))
        })
        .collect()
}

/// Whether `applied` (the flags' `worktree_applied`) still holds all of a
/// worktree's work: its branch is still at the commit applied and the
/// folder holds nothing uncommitted. Work after an apply is kept by a
/// delete unless it is discarded.
fn still_applied(info: &Info, applied: &Value) -> bool {
    let Some(tip) = applied["tip"].as_str() else {
        return false;
    };
    let branch = format!("refs/heads/{}", info.branch);
    let at = git(&info.repo, &["rev-parse", "--verify", "--quiet", &branch]);
    let clean = !info.path.exists()
        || git(&info.path, &["status", "--porcelain"]).is_ok_and(|s| s.is_empty());
    at.as_deref() == Ok(tip) && clean
}

/// A child's `branch` and `changed_files` for its result, when it worked
/// in a worktree.
pub fn result_fields(child_dir: &Path) -> Option<Value> {
    let info = Info::read(child_dir)?;
    let changed = changes(&info);
    Some(json!({"branch": info.branch, "changed_files": changed.files}))
}

/// `cwd` as a session takes it: a relative one joined to the server's
/// folder, none the server's folder itself.
fn resolve(cwd: Option<&str>, server_cwd: &Path) -> PathBuf {
    match cwd.map(PathBuf::from) {
        Some(p) if p.is_absolute() => p,
        Some(p) => server_cwd.join(p),
        None => server_cwd.to_path_buf(),
    }
}

/// `POST /sessions` with `worktree: true`: the worktree first, named after
/// the session's id, then the session in it; a session that cannot be
/// written takes its worktree back.
pub(crate) fn create_session(
    state: &ServeState,
    capability: &str,
    cwd: Option<&str>,
    tools: &[&str],
) -> SimpleResponse {
    let base = resolve(cwd, &state.server_cwd);
    let id = crate::ids::new_run_id();
    let made = match create(&base, &id) {
        Ok(made) => made,
        Err(r) => return SimpleResponse::json(r.status, r.body),
    };
    let created = state.sessions.create_session_as(
        id,
        capability,
        made.cwd.to_str(),
        tools,
        None,
        "session",
        None,
        None,
        &[("worktree", made.info.clone())],
    );
    match created {
        Ok(id) => SimpleResponse::json(200, json!({"id": id})),
        Err(e) => {
            if let Some(info) = Info::of(&json!({"worktree": made.info})) {
                let _ = remove(&info);
            }
            SimpleResponse::json(
                500,
                json!({"error": format!("could not create session: {e}")}),
            )
        }
    }
}

/// `POST /sessions/{id}/worktree/apply`: the body's `mode` (default
/// `merge`) checked, then `apply` off the async workers, since git can
/// take seconds.
pub(crate) async fn apply_route(state: &Arc<ServeState>, id: &str, body: &[u8]) -> SimpleResponse {
    let parsed: Value = if body.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        match serde_json::from_slice(body) {
            Ok(v @ Value::Object(_)) => v,
            _ => return SimpleResponse::json(400, json!({"error": "bad json"})),
        }
    };
    let mode = match parsed.get("mode") {
        None | Some(Value::Null) => "merge".to_string(),
        Some(Value::String(m)) if MODES.contains(&m.as_str()) => m.clone(),
        Some(_) => {
            return SimpleResponse::json(
                400,
                json!({"error": "mode must be merge, squash or patch"}),
            );
        }
    };
    let (state, id) = (state.clone(), id.to_string());
    let answered =
        tokio::task::spawn_blocking(move || apply(&state.sessions, &state.home, &id, &mode)).await;
    match answered {
        Ok(Ok(v)) => SimpleResponse::json(200, v),
        Ok(Err(r)) => SimpleResponse::json(r.status, r.body),
        Err(_) => SimpleResponse::json(500, json!({"error": "the apply panicked"})),
    }
}

pub(crate) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `POST /sessions/{id}/best-of`'s `n` bounds and default.
pub const BEST_OF: std::ops::RangeInclusive<u64> = 2..=6;
pub const BEST_OF_DEFAULT: u64 = 3;

/// One run a best of N asks for: the model and provider its turn is
/// pinned to, both `None` for the route's own order.
#[derive(Debug, Clone, PartialEq)]
struct Pick {
    model: Option<String>,
    provider: Option<String>,
}

/// The body of `POST /sessions/{id}/best-of`, checked: the picks and the
/// text; the error is the 400's sentence.
fn parse_best_of(body: &[u8], items: &[Value]) -> Result<(Vec<Pick>, String), String> {
    let body: Value = if body.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice(body).map_err(|_| "bad json".to_string())?
    };
    let n = match body.get("n") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_u64().filter(|n| BEST_OF.contains(n)).ok_or_else(|| {
            format!(
                "n must be a whole number from {} to {}",
                BEST_OF.start(),
                BEST_OF.end()
            )
        })?),
    };
    let picks = match body.get("routes") {
        None | Some(Value::Null) => {
            let n = n.unwrap_or(BEST_OF_DEFAULT);
            vec![
                Pick {
                    model: None,
                    provider: None
                };
                n as usize
            ]
        }
        Some(Value::Array(list)) => {
            let picks: Vec<Pick> = list
                .iter()
                .map(|r| {
                    let model = r.get("model").and_then(Value::as_str)?;
                    let provider = match r.get("provider") {
                        None | Some(Value::Null) => None,
                        Some(Value::String(p)) => Some(p.clone()),
                        Some(_) => return None,
                    };
                    Some(Pick {
                        model: Some(model.to_string()),
                        provider,
                    })
                })
                .collect::<Option<_>>()
                .ok_or("each of routes must be {model, provider?}")?;
            if !BEST_OF.contains(&(picks.len() as u64)) {
                return Err(format!(
                    "routes must hold {} to {} entries",
                    BEST_OF.start(),
                    BEST_OF.end()
                ));
            }
            if n.is_some_and(|n| n != picks.len() as u64) {
                return Err("n must equal the number of routes when both are given".into());
            }
            picks
        }
        Some(_) => return Err("routes must be a list of {model, provider?}".into()),
    };
    let text = match body.get("text") {
        Some(Value::String(t)) if !t.trim().is_empty() => t.clone(),
        Some(Value::String(_)) | None | Some(Value::Null) => items
            .iter()
            .rev()
            .find(|i| i["item"] == "user")
            .and_then(|i| i["data"]["text"].as_str())
            .filter(|t| !t.trim().is_empty())
            .map(str::to_string)
            .ok_or("the session has no message to run again; send text")?,
        Some(_) => return Err("text must be a string".into()),
    };
    Ok((picks, text))
}

/// Whether the session route offers `pick`'s model under its provider,
/// as `POST /sessions/{id}/turns` checks it.
fn offered(state: &ServeState, capability: &str, pick: &Pick) -> bool {
    let Some(model) = &pick.model else {
        return true;
    };
    let route = state
        .cfg
        .routes
        .get(capability)
        .or_else(|| state.cfg.routes.get("default"));
    let of = |p: &str| pick.provider.as_deref().is_none_or(|want| want == p);
    route.is_some_and(|r| {
        r.candidates
            .iter()
            .any(|c| &c.model == model && of(&c.provider))
            || crate::serve::route_models(
                r,
                &state.prices,
                &crate::probe::cached_local_models(&state.home),
            )
            .iter()
            .any(|e| &e.model == model && of(&e.provider))
    })
}

/// `POST /sessions/{id}/best-of`: one worktree session per pick, each
/// running `text`, a `best_of` item on the source and a watcher that logs
/// `best_of.result` once every run ended.
pub(crate) async fn best_of_route(
    state: &Arc<ServeState>,
    id: &str,
    body: &[u8],
    principal: &crate::remote::Principal,
) -> SimpleResponse {
    let dir = state.home.join("runs").join(id);
    let Ok(items) = log::read(&dir) else {
        return SimpleResponse::status_only(404);
    };
    let (picks, text) = match parse_best_of(body, &items) {
        Ok(v) => v,
        Err(e) => return SimpleResponse::json(400, json!({"error": e})),
    };
    let capability = items
        .first()
        .and_then(|h| h["capability"].as_str())
        .unwrap_or("default")
        .to_string();
    if let Some(bad) = picks.iter().find(|p| !offered(state, &capability, p)) {
        let model = bad.model.as_deref().unwrap_or_default();
        return SimpleResponse::json(
            400,
            json!({"error": format!("`{model}` is neither a candidate of this session's route nor a model its providers offer")}),
        );
    }
    if flags::read(&dir)
        .get("best_of")
        .is_some_and(|b| b["done"] == false)
    {
        return SimpleResponse::json(
            409,
            json!({"error": "a best of N of this session is still running"}),
        );
    }
    let (cwd, _) = crate::turn::session_settings(&items, &state.server_cwd);
    let tools: Vec<String> = items
        .iter()
        .find(|i| i["item"] == "session")
        .and_then(|i| i["data"]["tools"].as_array())
        .map(|t| {
            t.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let (state2, source, principal) = (state.clone(), id.to_string(), principal.clone());
    let made = tokio::task::spawn_blocking(move || {
        start_runs(
            &state2,
            &source,
            &cwd,
            &capability,
            &tools,
            &picks,
            &text,
            &principal,
        )
    })
    .await;
    match made {
        Ok(Ok(runs)) => SimpleResponse::json(200, json!({"runs": runs})),
        Ok(Err(r)) => SimpleResponse::json(r.status, r.body),
        Err(_) => SimpleResponse::json(500, json!({"error": "the best of N panicked"})),
    }
}

/// Makes and starts every run of a best of N from `source`, then logs its
/// `best_of` item and keeps the group in the source's flags. The first
/// worktree's refusal (a folder outside git) refuses the whole request.
#[allow(clippy::too_many_arguments)]
fn start_runs(
    state: &Arc<ServeState>,
    source: &str,
    cwd: &Path,
    capability: &str,
    tools: &[String],
    picks: &[Pick],
    text: &str,
    principal: &crate::remote::Principal,
) -> Result<Vec<String>, Refusal> {
    let n = picks.len();
    let tools: Vec<&str> = tools.iter().map(String::as_str).collect();
    let mut runs = Vec::new();
    for (index, pick) in picks.iter().enumerate() {
        let id = crate::ids::new_run_id();
        let made = match create(cwd, &id) {
            Ok(made) => made,
            Err(r) if runs.is_empty() => return Err(r),
            Err(_) => continue,
        };
        let title = match &pick.model {
            Some(model) => format!("Best of {n}: {model}"),
            None => format!("Best of {n}: run {}", index + 1),
        };
        let created = state.sessions.create_session_as(
            id,
            capability,
            made.cwd.to_str(),
            &tools,
            None,
            "session",
            None,
            Some(&title),
            &[
                ("worktree", made.info.clone()),
                ("best_of", json!({"source": source, "index": index})),
            ],
        );
        let Ok(run) = created else {
            if let Some(info) = Info::of(&json!({"worktree": made.info})) {
                let _ = remove(&info);
            }
            continue;
        };
        let opts = omnix::plugin::TurnOptions {
            model: pick.model.clone(),
            provider: pick.provider.clone(),
            ..Default::default()
        };
        let _ = crate::serve::start_turn(
            state,
            &run,
            text.to_string(),
            opts,
            Vec::new(),
            None,
            principal,
        );
        runs.push((run, pick.clone()));
    }
    let dir = state.home.join("runs").join(source);
    let listed: Vec<Value> = runs
        .iter()
        .map(|(id, p)| json!({"id": id, "model": p.model, "provider": p.provider}))
        .collect();
    crate::turn::record(
        &dir,
        &state.sessions,
        source,
        "best_of",
        json!({"runs": listed, "text": text}),
    );
    let ids: Vec<String> = runs.into_iter().map(|(id, _)| id).collect();
    flags::update(&dir, |f| {
        f.insert("best_of".into(), json!({"runs": ids, "done": false}));
    })
    .map_err(|e| Refusal::new(500, format!("could not write flags.json: {e}")))?;
    watch_group(state, source);
    Ok(ids)
}

/// How often a best of N watcher looks at its runs.
const GROUP_POLL: Duration = Duration::from_millis(300);

/// Starts the watcher of `source`'s best of N, unless one runs: once every
/// run's turn ended (a deleted run counts as ended), it logs
/// `best_of.result` on the source and marks the group done.
pub(crate) fn watch_group(state: &Arc<ServeState>, source: &str) {
    if !state
        .drivers
        .groups
        .lock()
        .unwrap()
        .insert(source.to_string())
    {
        return;
    }
    let (state, source) = (state.clone(), source.to_string());
    std::thread::spawn(move || {
        let dir = state.home.join("runs").join(&source);
        loop {
            std::thread::sleep(GROUP_POLL);
            if state.sessions.is_deleted(&source) {
                break;
            }
            let f = flags::read(&dir);
            let Some(group) = f.get("best_of").filter(|b| b["done"] == false) else {
                break;
            };
            let runs: Vec<String> = group["runs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            let ended = |id: &String| {
                state.sessions.is_deleted(id)
                    || (!state.sessions.is_running(id) && state.sessions.parked(id).is_none())
            };
            if !runs.iter().all(ended) {
                continue;
            }
            let rows: Vec<Value> = runs
                .iter()
                .filter(|id| !state.sessions.is_deleted(id))
                .map(|id| compare_row(&state, id))
                .collect();
            crate::turn::record(
                &dir,
                &state.sessions,
                &source,
                "best_of.result",
                json!({"runs": rows}),
            );
            let _ = flags::update(&dir, |f| {
                if let Some(b) = f.get_mut("best_of") {
                    b["done"] = json!(true);
                }
            });
            break;
        }
        state.drivers.groups.lock().unwrap().remove(&source);
    });
}

/// One run's row of the compare card (`docs/omnix.md` 4.10's `best_of.result`).
fn compare_row(state: &ServeState, id: &str) -> Value {
    let dir = state.home.join("runs").join(id);
    let row = state.sessions.row(id).unwrap_or_default();
    let info = Info::read(&dir);
    let changed = info.as_ref().map(changes).unwrap_or_default();
    let items = log::read(&dir).unwrap_or_default();
    let summary: Option<String> = crate::goals::last_reply(&items)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(160).collect());
    json!({
        "id": id,
        "branch": info.map(|i| i.branch),
        "model": row["model"],
        "provider": row["provider"],
        "state": row["state"],
        "changed_files": changed.files,
        "added": changed.added,
        "removed": changed.removed,
        "cost_usd": row["cost_usd"],
        "summary": summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::goals::rig::{Rig, git, repo, script, wait_until};

    fn rig() -> Rig {
        Rig::new(script("stub", &[], "done"), script("judge", &[], "{}"))
    }

    /// A worktree session made through `POST /sessions`' path: its id.
    fn worktree_session(rig: &Rig, cwd: &Path) -> String {
        let resp = create_session(&rig.state, "default", cwd.to_str(), &[]);
        assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(&resp.body));
        let body: Value = serde_json::from_slice(&resp.body).unwrap();
        body["id"].as_str().unwrap().to_string()
    }

    /// `worktree: true` makes `omnix/<id>` at
    /// `<repo>/.omnix/worktrees/<id>`, the session's cwd the same
    /// subfolder there, the row carrying `{path, branch, base}`, the folder
    /// excluded once so the main checkout stays clean.
    #[test]
    fn a_worktree_session_works_on_its_own_branch_in_its_own_folder() {
        let rig = rig();
        let repo = repo();
        std::fs::create_dir_all(repo.path().join("sub")).unwrap();
        std::fs::write(repo.path().join("sub/b.txt"), "b\n").unwrap();
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-qm", "sub"]);
        let id = worktree_session(&rig, &repo.path().join("sub"));
        let row = rig.state.sessions.row(&id).unwrap();
        let w = &row["worktree"];
        assert_eq!(w["branch"], format!("omnix/{id}"));
        assert_eq!(w["base"], "main");
        assert!(w["applied"].is_null());
        let path = PathBuf::from(w["path"].as_str().unwrap());
        assert!(path.ends_with(Path::new(".omnix").join("worktrees").join(&id)));
        assert_eq!(
            PathBuf::from(row["cwd"].as_str().unwrap()),
            path.join("sub")
        );
        assert!(path.join("sub").join("b.txt").is_file());
        assert_eq!(
            git(&path, &["branch", "--show-current"]),
            format!("omnix/{id}")
        );
        // A second session adds no second exclude line, and the main
        // checkout never lists the folder.
        worktree_session(&rig, repo.path());
        let exclude = std::fs::read_to_string(repo.path().join(".git/info/exclude")).unwrap();
        assert_eq!(exclude.lines().filter(|l| *l == EXCLUDE_LINE).count(), 1);
        assert_eq!(git(repo.path(), &["status", "--porcelain"]), "");
    }

    /// A folder outside git, a detached HEAD and a bad `worktree` value are
    /// 400s naming why; no session is made.
    #[test]
    fn a_folder_outside_git_or_a_detached_head_is_refused_by_name() {
        let rig = rig();
        let plain = tempfile::tempdir().unwrap();
        let resp = create_session(&rig.state, "default", plain.path().to_str(), &[]);
        assert_eq!(resp.status, 400);
        let body: Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(
            body["error"].as_str().unwrap().ends_with(
                "is not inside a git repository, so a session there cannot have a worktree"
            ),
            "{body}"
        );
        let repo = repo();
        let head = git(repo.path(), &["rev-parse", "HEAD"]);
        git(repo.path(), &["checkout", "-q", "--detach", &head]);
        let resp = create_session(&rig.state, "default", repo.path().to_str(), &[]);
        assert_eq!(resp.status, 400);
        assert!(String::from_utf8_lossy(&resp.body).contains("its HEAD is detached"));
        assert!(rig.state.sessions.list_ids().is_empty());
    }

    fn wt_path(rig: &Rig, id: &str) -> PathBuf {
        Info::read(&rig.dir(id)).unwrap().path
    }

    fn refused(r: Result<Value, Refusal>) -> (u16, String) {
        let r = r.unwrap_err();
        (
            r.status,
            r.body["refused"].as_str().unwrap_or_default().to_string(),
        )
    }

    /// An apply commits the worktree's own work, then merges,
    /// squashes or patches it onto the base, and the row says it was
    /// applied; nothing is forced.
    #[test]
    fn apply_merges_squashes_or_patches_the_branch_onto_its_base() {
        let rig = rig();
        let repo = repo();
        for (mode, file) in [("merge", "m.txt"), ("squash", "s.txt"), ("patch", "p.txt")] {
            let id = worktree_session(&rig, repo.path());
            std::fs::write(wt_path(&rig, &id).join(file), "new\n").unwrap();
            let out = apply(&rig.state.sessions, rig.home.path(), &id, mode).unwrap();
            assert_eq!(out["files"], json!([file]), "{mode}");
            assert_eq!(out["base"], "main");
            let row = rig.state.sessions.row(&id).unwrap();
            assert_eq!(row["worktree"]["applied"]["mode"], mode);
            assert!(repo.path().join(file).is_file(), "{mode}");
            match mode {
                "merge" => {
                    let parents = git(repo.path(), &["rev-list", "--parents", "-n", "1", "HEAD"]);
                    assert_eq!(parents.split(' ').count(), 3, "a merge commit");
                    assert_eq!(out["commit"], git(repo.path(), &["rev-parse", "HEAD"]));
                }
                "squash" => {
                    let parents = git(repo.path(), &["rev-list", "--parents", "-n", "1", "HEAD"]);
                    assert_eq!(parents.split(' ').count(), 2, "one plain commit");
                }
                _ => {
                    assert!(out["commit"].is_null());
                    assert!(git(repo.path(), &["status", "--porcelain"]).contains(file));
                }
            }
        }
    }

    /// A dirty base, a conflict, an empty branch, a busy session
    /// and a session with no worktree are each 409s with their own
    /// `refused`, and none writes the base.
    #[test]
    fn apply_refuses_a_dirty_base_a_conflict_an_empty_branch_and_a_busy_session() {
        let rig = rig();
        let repo = repo();
        let empty = worktree_session(&rig, repo.path());
        assert_eq!(
            refused(apply(&rig.state.sessions, rig.home.path(), &empty, "merge")),
            (409, "empty".into())
        );
        let busy = worktree_session(&rig, repo.path());
        assert!(rig.state.sessions.try_start_turn(&busy));
        assert_eq!(
            refused(apply(&rig.state.sessions, rig.home.path(), &busy, "merge")),
            (409, "busy".into())
        );
        let plain = rig.session(repo.path());
        assert_eq!(
            refused(apply(&rig.state.sessions, rig.home.path(), &plain, "merge")),
            (409, "none".into())
        );
        let id = worktree_session(&rig, repo.path());
        std::fs::write(wt_path(&rig, &id).join("a.txt"), "one\nTWO\nthree\n").unwrap();
        std::fs::write(repo.path().join("a.txt"), "one\n2\nthree\n").unwrap();
        assert_eq!(
            refused(apply(&rig.state.sessions, rig.home.path(), &id, "merge")),
            (409, "dirty".into())
        );
        assert!(
            !git(&wt_path(&rig, &id), &["status", "--porcelain"]).is_empty(),
            "a refusal for the base commits nothing in the worktree either"
        );
        git(repo.path(), &["commit", "-qam", "base moved"]);
        let before = git(repo.path(), &["rev-parse", "HEAD"]);
        let err = apply(&rig.state.sessions, rig.home.path(), &id, "merge").unwrap_err();
        assert_eq!(err.body["refused"], "conflict");
        assert_eq!(err.body["files"], json!(["a.txt"]));
        assert_eq!(git(repo.path(), &["rev-parse", "HEAD"]), before);
        assert_eq!(git(repo.path(), &["status", "--porcelain"]), "");
        assert!(rig.state.sessions.row(&id).unwrap()["worktree"]["applied"].is_null());
    }

    /// A delete keeps an unapplied worktree and its branch and
    /// lists them; an applied one, or any with `?discard=1`, goes with
    /// its session.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_delete_keeps_an_unapplied_worktree_unless_it_was_applied_or_discarded() {
        let rig = rig();
        let repo = repo();
        let kept = worktree_session(&rig, repo.path());
        let applied = worktree_session(&rig, repo.path());
        let discarded = worktree_session(&rig, repo.path());
        std::fs::write(wt_path(&rig, &applied).join("x.txt"), "x\n").unwrap();
        apply(&rig.state.sessions, rig.home.path(), &applied, "merge").unwrap();
        let paths: Vec<PathBuf> = [&kept, &applied, &discarded]
            .iter()
            .map(|id| wt_path(&rig, id))
            .collect();
        let (_, left) =
            crate::serve::delete_family_with(rig.state.clone(), kept.clone(), false, false)
                .await
                .unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0]["id"], kept);
        assert_eq!(left[0]["branch"], format!("omnix/{kept}"));
        assert!(paths[0].is_dir());
        let (_, left) =
            crate::serve::delete_family_with(rig.state.clone(), applied.clone(), false, false)
                .await
                .unwrap();
        assert!(left.is_empty());
        assert!(!paths[1].exists());
        let (_, left) =
            crate::serve::delete_family_with(rig.state.clone(), discarded.clone(), false, true)
                .await
                .unwrap();
        assert!(left.is_empty());
        assert!(!paths[2].exists());
        let branches = git(repo.path(), &["branch", "--list", "omnix/*"]);
        assert!(branches.contains(&kept), "{branches}");
        assert!(!branches.contains(&applied) && !branches.contains(&discarded));
    }

    /// Every route here is named in the phone scope table: the
    /// apply needs `approve`, the other writers `steer`, the loops listing
    /// `read`.
    #[test]
    fn the_phone_scope_table_names_every_route_of_this_track() {
        use crate::remote::{Need, need};
        // An apply writes the base with no card, so it
        // needs approve.
        assert_eq!(
            need("POST", &["sessions", "a1", "worktree", "apply"]),
            Need::Approve
        );
        for (method, path) in [
            ("POST", "sessions/a1/best-of"),
            ("POST", "sessions/a1/goal"),
            ("DELETE", "sessions/a1/goal"),
            ("POST", "sessions/a1/loops"),
            ("DELETE", "sessions/a1/loops/b2"),
        ] {
            let segments: Vec<&str> = path.split('/').collect();
            assert_eq!(need(method, &segments), Need::Steer, "{method} {path}");
        }
        assert_eq!(need("GET", &["sessions", "a1", "loops"]), Need::Read);
    }

    /// A best of 2 on two routes makes two worktree sessions from
    /// the same prompt, logs `best_of` at once and `best_of.result` once
    /// both ended, each row naming its branch, files, size and summary.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_best_of_runs_the_prompt_in_worktrees_and_compares_them_when_all_end() {
        // The stub's turns wait on its `seen` lock, held on a thread of its
        // own until the file below is written: a run that ended first was
        // compared before the change.
        let stub = script("stub", &[], "done");
        let seen = stub.seen.clone();
        let rig = Rig::new(stub, script("judge", &[], "{}"));
        let repo = repo();
        let source = rig.session(repo.path());
        omnix::log::append_item(&rig.dir(&source), "user", json!({"text": "fix it"})).unwrap();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let (locked, is_locked) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _held = seen.lock().unwrap();
            locked.send(()).unwrap();
            let _ = gate.recv();
        });
        is_locked.recv().unwrap();
        let resp = best_of_route(
            &rig.state,
            &source,
            br#"{"routes": [{"model": "m", "provider": "stub"}, {"model": "m"}]}"#,
            &crate::remote::Principal::Loopback,
        )
        .await;
        assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(&resp.body));
        let runs: Vec<String> = serde_json::from_slice::<Value>(&resp.body).unwrap()["runs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(runs.len(), 2);
        // One run changes a file while the other leaves the tree alone.
        std::fs::write(wt_path(&rig, &runs[0]).join("c.txt"), "1\n2\n").unwrap();
        for run in &runs {
            let row = rig.state.sessions.row(run).unwrap();
            assert_eq!(row["best_of"]["source"], source);
            assert_eq!(row["worktree"]["base"], "main");
        }
        release.send(()).unwrap();
        holder.join().unwrap();
        // The group is marked done after its result is logged: waiting on
        // the result alone read the flag before that second write. The
        // bound only guards a hang: the wait returns as soon as the flag
        // shows, and a loaded machine was seen running past 20 s.
        assert!(wait_until(std::time::Duration::from_secs(120), || {
            rig.flags(&source)["best_of"]["done"] == true
        }));
        let items = rig.items(&source);
        let started = items.iter().find(|i| i["item"] == "best_of").unwrap();
        assert_eq!(started["data"]["text"], "fix it");
        let result = &items
            .iter()
            .find(|i| i["item"] == "best_of.result")
            .unwrap()["data"];
        let rows = result["runs"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["branch"], format!("omnix/{}", runs[0]));
        assert_eq!(rows[0]["changed_files"], json!(["c.txt"]));
        assert_eq!(rows[0]["added"], 2);
        assert_eq!(rows[0]["summary"], "done");
        assert_eq!(rows[1]["changed_files"], json!([]));
        assert_eq!(rows[1]["model"], "m");
        for run in &runs {
            let user = rig
                .items(run)
                .into_iter()
                .find(|i| i["item"] == "user")
                .unwrap();
            assert_eq!(user["data"]["text"], "fix it");
        }
        assert_eq!(rig.flags(&source)["best_of"]["done"], true);
        // The source's row is not moved off `done` by the two items.
        assert_eq!(rig.state.sessions.row(&source).unwrap()["state"], "idle");
    }

    /// A best of N refuses a model the route does not offer, an `n` out of
    /// range and a session with no message to run, before any worktree.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_best_of_refuses_an_unknown_model_a_bad_n_and_a_missing_prompt() {
        let rig = rig();
        let repo = repo();
        let source = rig.session(repo.path());
        let lo = crate::remote::Principal::Loopback;
        for (body, says) in [
            (
                &br#"{"text": "x", "routes": [{"model": "nope"}, {"model": "m"}]}"#[..],
                "`nope` is neither",
            ),
            (
                br#"{"text": "x", "n": 9}"#,
                "n must be a whole number from 2 to 6",
            ),
            (
                br#"{}"#,
                "the session has no message to run again; send text",
            ),
        ] {
            let resp = best_of_route(&rig.state, &source, body, &lo).await;
            assert_eq!(resp.status, 400);
            assert!(String::from_utf8_lossy(&resp.body).contains(says), "{says}");
        }
        assert_eq!(rig.state.sessions.list_ids(), vec![source]);
    }

    /// A plain fork of a worktree session holds neither
    /// the worktree nor the best of N, so discarding the fork leaves the
    /// source's worktree and branch alone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_fork_of_a_worktree_session_never_takes_its_worktree() {
        let rig = rig();
        let repo = repo();
        let source = worktree_session(&rig, repo.path());
        let path = wt_path(&rig, &source);
        let fork = rig.state.sessions.fork(&source, None).unwrap();
        assert!(Info::read(&rig.dir(&fork)).is_none());
        assert!(rig.state.sessions.row(&fork).unwrap()["worktree"].is_null());
        let (_, left) = crate::serve::delete_family_with(rig.state.clone(), fork, false, true)
            .await
            .unwrap();
        assert!(left.is_empty());
        assert!(path.is_dir());
        let branches = git(repo.path(), &["branch", "--list", "omnix/*"]);
        assert!(branches.contains(&source), "{branches}");
    }

    /// Work done after an apply, left uncommitted or
    /// committed on the branch, keeps the worktree on a delete unless it
    /// is discarded.
    #[tokio::test(flavor = "multi_thread")]
    async fn work_after_an_apply_keeps_the_worktree_on_a_delete() {
        let rig = rig();
        let repo = repo();
        let edited = worktree_session(&rig, repo.path());
        let committed = worktree_session(&rig, repo.path());
        for id in [&edited, &committed] {
            std::fs::write(wt_path(&rig, id).join(format!("{id}.txt")), "x\n").unwrap();
            apply(&rig.state.sessions, rig.home.path(), id, "merge").unwrap();
            std::fs::write(wt_path(&rig, id).join("later.txt"), "later\n").unwrap();
        }
        git(&wt_path(&rig, &committed), &["add", "-A"]);
        git(&wt_path(&rig, &committed), &["commit", "-qm", "later"]);
        for id in [edited, committed] {
            let path = wt_path(&rig, &id);
            let (_, left) =
                crate::serve::delete_family_with(rig.state.clone(), id.clone(), false, false)
                    .await
                    .unwrap();
            assert_eq!(left.len(), 1, "{id}");
            assert!(path.join("later.txt").is_file(), "{id}");
        }
    }

    /// A squash whose commit a hook refuses takes its
    /// staged work back, so the base is left as it was.
    #[test]
    fn a_squash_its_commit_hook_refuses_leaves_the_base_as_it_was() {
        let rig = rig();
        let repo = repo();
        let id = worktree_session(&rig, repo.path());
        std::fs::write(
            wt_path(&rig, &id).join("n.txt"),
            "n
",
        )
        .unwrap();
        // Refuses every commit but a worktree's under `.omnix`.
        let hook = repo.path().join(".git/hooks/pre-commit");
        std::fs::write(
            &hook,
            "#!/bin/sh
case \"$PWD\" in */.omnix/*) exit 0;; esac
exit 1
",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let err = apply(&rig.state.sessions, rig.home.path(), &id, "squash").unwrap_err();
        assert_eq!(err.status, 500);
        assert!(
            err.sentence().ends_with("main was not changed"),
            "{}",
            err.sentence()
        );
        assert_eq!(git(repo.path(), &["status", "--porcelain"]), "");
        assert!(!repo.path().join("n.txt").exists());
    }

    /// An apply's file list and a conflict's name a path
    /// past ASCII as it is, never quoted.
    #[test]
    fn an_apply_names_a_non_ascii_path_as_it_is() {
        let rig = rig();
        let repo = repo();
        let name = "\u{e9}t\u{e9}.txt";
        std::fs::write(repo.path().join(name), "a\n").unwrap();
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-qm", "accent"]);
        let clean = worktree_session(&rig, repo.path());
        let conflicted = worktree_session(&rig, repo.path());
        std::fs::write(wt_path(&rig, &clean).join(name), "b\n").unwrap();
        let out = apply(&rig.state.sessions, rig.home.path(), &clean, "merge").unwrap();
        assert_eq!(out["files"], json!([name]));
        std::fs::write(wt_path(&rig, &conflicted).join(name), "c\n").unwrap();
        let err = apply(&rig.state.sessions, rig.home.path(), &conflicted, "merge").unwrap_err();
        assert_eq!(err.body["files"], json!([name]));
    }

    /// A rename reads as the old path and the new one, and
    /// a path past ASCII as it is, never quoted.
    #[test]
    fn changes_name_a_renamed_and_a_non_ascii_path_as_they_are() {
        let rig = rig();
        let repo = repo();
        let id = worktree_session(&rig, repo.path());
        let path = wt_path(&rig, &id);
        git(&path, &["mv", "a.txt", "b.txt"]);
        std::fs::write(path.join("\u{e9}.txt"), "x\ny").unwrap();
        let c = changes(&Info::read(&rig.dir(&id)).unwrap());
        assert_eq!(c.files, ["a.txt", "b.txt", "\u{e9}.txt"]);
        assert_eq!((c.added, c.removed), (5, 3));
    }

    /// Every route here answers 404 for a session
    /// that does not exist, a run folder holding no log included (one a
    /// create left half made), as the other session routes do.
    #[tokio::test(flavor = "multi_thread")]
    async fn every_route_of_this_track_is_a_404_for_an_unknown_session() {
        let rig = rig();
        let ghost = crate::ids::new_run_id();
        std::fs::create_dir_all(rig.dir(&ghost)).unwrap();
        for (method, path) in [
            ("POST", format!("sessions/{ghost}/worktree/apply")),
            ("POST", format!("sessions/{ghost}/best-of")),
            ("POST", format!("sessions/{ghost}/goal")),
            ("DELETE", format!("sessions/{ghost}/goal")),
            ("POST", format!("sessions/{ghost}/loops")),
            ("GET", format!("sessions/{ghost}/loops")),
            ("DELETE", format!("sessions/{ghost}/loops/x1")),
        ] {
            let req = crate::serve::ParsedRequest {
                method: method.into(),
                path: format!("/{path}"),
                headers: Vec::new(),
                body: br#"{"text": "g", "interval_secs": 60, "prompt": "p"}"#.to_vec(),
            };
            let segments: Vec<&str> = path.split('/').collect();
            let resp = crate::serve::route(
                &req,
                method,
                &segments,
                &rig.state,
                &crate::remote::Principal::Loopback,
            )
            .await;
            assert_eq!(resp.status, 404, "{method} {path}");
        }
    }
}

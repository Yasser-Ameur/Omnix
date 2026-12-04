//! Per-turn file checkpoints, undo and redo (`docs/omnix.md`
//! 4.10's `POST /sessions/{id}/turns/{turn}/undo` row).
//!
//! In a git tree a turn is snapshotted as it starts (`begin`): `git stash
//! create` for the tracked changes, then every file under the session's cwd,
//! untracked ones included, added to a temporary index of the session's own
//! (`<run>/checkpoints/index`, so the user's own index, stash list and HEAD
//! never move) and committed as a dangling commit whose parent is the stash
//! commit (or HEAD). That index stores each file's bytes and mode as they
//! are, with no line-ending or attribute filter (`GIT_ATTR_SOURCE` the empty
//! tree, on git 2.42 and later), so an undo writes back exactly what was
//! there; it is kept across the session's turns for its stat cache, so only
//! a session's first snapshot reads every file under the cwd. An untracked
//! file larger than `UNTRACKED_CAP` is never snapshotted, so a dataset or a
//! video is not hashed into the user's object store: a snapshot drops it
//! from the session's index, and a file over the cap at any of a turn's
//! snapshots is never that turn's. Every turn start pays one snapshot, a
//! chat-only turn too.
//!
//! A turn's files are only those its own steps wrote, never whatever else
//! changed in the folder meanwhile (the user's editor, another process): the
//! tree is snapshotted again around each own call that is not a reader
//! (`around`), and around each step a delegated CLI reports (`delegated`),
//! and the paths that changed inside those windows are the turn's. A
//! delegated step's window opens at the tree of the CLI's last closed step
//! (or the turn start), never at a snapshot taken as its call arrives, and
//! closes at its result: Claude Code may run a step before its call line is
//! handled, and codex reports a step only once it finished, so either order
//! of the step and its events is caught. A file the user saved between two
//! steps counts as the turn's. A delegated edit's named path counts too.
//! As `turn.done` is logged (`finish`) the after state is kept (a second
//! snapshot commit), the turn's files are those of its windows that differ
//! between the two commits, written to `state.json`, and logged as a
//! `checkpoint.files` item for the client's confirm dialog.
//!
//! Outside git, each file an own `apply_patch` names is copied into
//! `<run>/checkpoints/<turn>/before` before the tool runs (`before_write`),
//! and at the end into `after`. The `checkpoint` item `{turn, snapshot,
//! repo}` is logged before the turn's first write; a git turn that wrote
//! only through a command logs it as the turn ends. `undo` writes back
//! exactly the turn's files, and only when each still reads as the turn
//! left it; `redo` reverses one undo the same way. Each file is written to
//! a temporary file beside it and renamed into place, and a failure puts
//! back the files already written. Whether a turn is undone is read off the
//! log's last `undo` or `redo` item for it, so a restart or a replay agrees
//! with the files.
//!
//! Limits: a snapshot commit is unreferenced, so `git gc` may prune it after
//! `gc.pruneExpire` (two weeks by default), and undo then refuses; files the
//! repo ignores are not in a git snapshot; a symlink is restored only on
//! Unix; outside git, a delegated CLI's own edits (claude's Edit, codex's
//! file_change) cannot be copied before they land, so such a turn gets no
//! checkpoint, and a file an own `run_command` writes or deletes is never
//! copied either, so an undo leaves it and its dialog does not list it; the
//! pending checkpoint lives in memory, so a turn parked across a server
//! restart logs no `checkpoint.files` and offers no undo; removing a file a
//! turn added also removes the folders that leaves
//! empty, one the user had left empty before the turn included, since a
//! git snapshot holds no empty folder; a nested repository under the cwd
//! is snapshotted as its commit id only, so a file the turn changed inside
//! it is never the turn's and an undo leaves it, and a commit made inside
//! it is not undone either; `EMPTY_TREE` is SHA-1's, so in a SHA-256
//! repository every snapshot fails and a turn offers no undo; a snapshot
//! hashes every changed untracked file under the cap into the user's own
//! object store, however many there are, so a large unignored folder
//! (a `node_modules` with no `.gitignore`) slows every turn start and
//! command call and grows `.git` until gc prunes it; and on a
//! case-insensitive file system a case-only rename (`Readme.md` to
//! `README.md`) cannot be undone: the old name reads the new file's bytes,
//! so the undo is refused as changed since the turn.
//!
//! The stash commit under a snapshot is never read back: it is there only
//! so the snapshot's history names the user's own uncommitted state.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use omnix::log;
use serde_json::{Value, json};

use crate::session::Sessions;

/// An untracked file larger than this is left out of every snapshot.
const UNTRACKED_CAP: u64 = 16 << 20;

/// Calls that never change a file, own and delegated: no window around them.
const READERS: &[&str] = &[
    "read_file",
    "list_dir",
    "grep_files",
    "skills_list",
    "skill_view",
    "recall",
    "session_search",
    "agent_wait",
    "Read",
    "Glob",
    "Grep",
    "LS",
    "WebFetch",
    "WebSearch",
    "TodoWrite",
    "web_search",
    "todo_list",
];

/// The checkpoint of the turn a session is running, kept on `Sessions`.
pub struct Pending {
    turn: String,
    cwd: PathBuf,
    /// `<run>/checkpoints/<turn>`.
    store: PathBuf,
    /// The repo root and the snapshot taken as the turn began.
    repo: Option<(PathBuf, String)>,
    /// Whether the `checkpoint` item is logged yet.
    logged: bool,
    /// Outside git: the cwd-relative paths copied into `before`.
    saved: BTreeSet<String>,
    /// In git: the cwd-relative paths the turn's own steps changed or
    /// named; only these can be the turn's files.
    touched: BTreeSet<String>,
    /// In git: the tree a delegated CLI's open steps started from, with
    /// their ids.
    window: Option<(String, BTreeSet<String>)>,
    /// In git: the tree at the CLI's last closed step, where the next
    /// step's window starts.
    mark: Option<String>,
    /// In git: the untracked paths any of the turn's snapshots found over
    /// `UNTRACKED_CAP`, which are never the turn's files.
    big: BTreeSet<String>,
}

impl Pending {
    /// Snapshots the tree now and adds every path that changed since
    /// `start` to `touched`: the new tree.
    fn touch_since(&mut self, start: &str) -> Option<String> {
        let now = self.snap()?;
        if let Some(files) = changed(&self.cwd, start, &now) {
            self.touched.extend(files);
        }
        Some(now)
    }

    /// `tree` of the cwd now, noting its over-cap files in `big`.
    fn snap(&mut self) -> Option<String> {
        tree(&self.cwd, &self.store, &mut self.big)
    }
}

/// A file as it stands on disk or in a snapshot.
#[derive(Debug, PartialEq)]
enum Entry {
    /// Its bytes, and whether it is executable (always false off Unix).
    File(Vec<u8>, bool),
    /// A symlink's target.
    Link(Vec<u8>),
}

/// Where one side of a turn (before or after it) is read from.
enum Side<'a> {
    Git(&'a str),
    Folder(PathBuf),
}

/// Starts the checkpoint of the turn `POST .../turns` named for `id`, once
/// per turn id (a steer the turn chains keeps it). A session with no turn
/// id (a spawned child) gets none.
pub fn begin(run_dir: &Path, sessions: &Sessions, id: &str, cwd: &Path) {
    let Some(turn) = sessions.turn_id(id) else {
        return;
    };
    if sessions
        .checkpoint(id)
        .is_some_and(|p| p.lock().unwrap().turn == turn)
    {
        return;
    }
    let store = run_dir.join("checkpoints").join(&turn);
    let mut big = BTreeSet::new();
    let repo = git(cwd, &["rev-parse", "--show-toplevel"], None).and_then(|root| {
        std::fs::create_dir_all(&store).ok()?;
        let base = git(cwd, &["stash", "create"], None)
            .filter(|s| !s.is_empty())
            .or_else(|| git(cwd, &["rev-parse", "--verify", "-q", "HEAD"], None));
        let snapshot =
            tree(cwd, &store, &mut big).and_then(|t| commit(cwd, &t, base.as_deref()))?;
        Some((PathBuf::from(root), snapshot))
    });
    sessions.set_checkpoint(
        id,
        Pending {
            turn,
            cwd: cwd.to_path_buf(),
            store,
            repo,
            logged: false,
            saved: BTreeSet::new(),
            touched: BTreeSet::new(),
            window: None,
            mark: None,
            big,
        },
    );
}

/// The checkpoint of `id`'s turn in flight, if `begin` kept one for it.
fn live(sessions: &Sessions, id: &str) -> Option<Arc<Mutex<Pending>>> {
    let pending = sessions.checkpoint(id)?;
    let turn = sessions.turn_id(id)?;
    let same = pending.lock().unwrap().turn == turn;
    same.then_some(pending)
}

/// The cwd-relative files an own tool call is about to write, `None` for a
/// call that writes none: `apply_patch`'s sections.
fn writes(name: &str, args: &Value) -> Option<Vec<String>> {
    if name != "apply_patch" {
        return None;
    }
    let patch = args.get("patch").and_then(Value::as_str)?;
    Some(
        patch
            .lines()
            .filter_map(|line| {
                [
                    "*** Add File: ",
                    "*** Update File: ",
                    "*** Delete File: ",
                    "*** Move to: ",
                ]
                .iter()
                .find_map(|prefix| line.strip_prefix(prefix))
            })
            .map(|p| p.trim().to_string())
            .collect(),
    )
}

/// Whether a delegated CLI call (`tool.call` with `delegated`) edits files.
fn is_delegated_write(name: &str) -> bool {
    matches!(
        name,
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "file_change"
    )
}

/// Runs an own tool `call`: first `before_write` for the files it names,
/// then, in git and for a call that is not a reader, a snapshot before and
/// after it, so the paths that changed meanwhile become the turn's.
pub fn around<T>(
    run_dir: &Path,
    sessions: &Sessions,
    id: &str,
    name: &str,
    args: &Value,
    call: impl FnOnce() -> T,
) -> T {
    if let Some(paths) = writes(name, args) {
        before_write(run_dir, sessions, id, Some(&paths));
    }
    let start = live(sessions, id)
        .filter(|_| !READERS.contains(&name))
        .and_then(|pending| {
            let start = {
                let mut p = pending.lock().unwrap();
                p.repo.as_ref()?;
                p.snap()?
            };
            Some((pending, start))
        });
    let out = call();
    if let Some((pending, start)) = start {
        pending.lock().unwrap().touch_since(&start);
    }
    out
}

/// Runs as a delegated CLI's step is logged (`kind` `tool.call` or
/// `tool.result`, `data` as logged): logs the `checkpoint` before an edit,
/// and in git opens or closes the step's window (the module's rustdoc).
pub fn delegated(run_dir: &Path, sessions: &Sessions, id: &str, kind: &str, data: &Value) {
    let name = data["name"].as_str().unwrap_or_default();
    if kind == "tool.call" && is_delegated_write(name) {
        before_write(run_dir, sessions, id, None);
    }
    let Some(pending) = live(sessions, id) else {
        return;
    };
    let mut p = pending.lock().unwrap();
    let Some((_, before)) = p.repo.clone() else {
        return;
    };
    let step = data["id"].as_str().unwrap_or_default().to_string();
    if kind == "tool.call" {
        if READERS.contains(&name) {
            return;
        }
        let input = &data["input"];
        let changes = input["changes"].as_array().into_iter().flatten();
        let named = [&input["file_path"], &input["notebook_path"]]
            .into_iter()
            .chain(changes.map(|c| &c["path"]))
            .filter_map(Value::as_str)
            .filter_map(|path| relative(&p.cwd, path))
            .collect::<Vec<_>>();
        p.touched.extend(named);
        if let Some((_, open)) = &mut p.window {
            open.insert(step);
        } else {
            let start = p.mark.clone().unwrap_or(before);
            p.window = Some((start, BTreeSet::from([step])));
        }
        return;
    }
    let Some((start, open)) = &mut p.window else {
        return;
    };
    if !open.remove(&step) {
        return;
    }
    let start = start.clone();
    if open.is_empty() {
        p.window = None;
    }
    // A failed snapshot keeps the last mark, so the next window does not
    // widen back to the turn start.
    if let Some(now) = p.touch_since(&start) {
        p.mark = Some(now);
    }
}

/// Runs before a write: outside git, copies each of `paths` the turn has
/// not saved yet into `before` (`None`, a delegated edit, cannot be
/// copied); then logs the `checkpoint` item if it is not logged yet.
fn before_write(run_dir: &Path, sessions: &Sessions, id: &str, paths: Option<&[String]>) {
    let Some(pending) = live(sessions, id) else {
        return;
    };
    let mut p = pending.lock().unwrap();
    if p.repo.is_none() {
        for rel in paths.unwrap_or_default() {
            let Some(rel) = relative(&p.cwd, rel) else {
                continue;
            };
            if p.saved.contains(&rel) {
                continue;
            }
            let from = p.cwd.join(&rel);
            let to = p.store.join("before").join(&rel);
            let copied = match std::fs::symlink_metadata(&from) {
                Ok(meta) if meta.is_file() => {
                    to.parent()
                        .is_some_and(|d| std::fs::create_dir_all(d).is_ok())
                        && std::fs::copy(&from, &to).is_ok()
                }
                Ok(_) => false,
                Err(e) => e.kind() == ErrorKind::NotFound,
            };
            if copied {
                p.saved.insert(rel);
            }
        }
        if p.saved.is_empty() {
            return;
        }
    }
    log_checkpoint(run_dir, sessions, id, &mut p);
}

/// Called as the turn's `turn.done` is logged (`turn::record`): keeps the
/// after state, writes `state.json` with the files the turn changed, and
/// logs them as `checkpoint.files` (again for each turn a steer chains,
/// the last one standing).
pub fn finish(run_dir: &Path, sessions: &Sessions, id: &str) {
    let Some(pending) = live(sessions, id) else {
        return;
    };
    let mut p = pending.lock().unwrap();
    let (after, files) = match p.repo.clone() {
        Some((_, before)) => {
            if let Some((start, _)) = p.window.take() {
                p.touch_since(&start);
            }
            let Some(after) = p.snap().and_then(|t| commit(&p.cwd, &t, Some(&before))) else {
                return;
            };
            let Some(differ) = changed(&p.cwd, &before, &after) else {
                return;
            };
            let files = p
                .touched
                .intersection(&differ)
                .filter(|f| !p.big.contains(*f))
                .cloned()
                .collect();
            (Some(after), files)
        }
        None => {
            let mut files = Vec::new();
            for rel in &p.saved {
                let before = read(&p.store.join("before").join(rel));
                let now = read(&p.cwd.join(rel));
                let (Ok(before), Ok(now)) = (before, now) else {
                    continue;
                };
                if before == now {
                    continue;
                }
                if now.is_some() && write(&p.store.join("after"), rel, now.as_ref()).is_err() {
                    continue;
                }
                files.push(rel.clone());
            }
            (None, files)
        }
    };
    if files.is_empty() && !p.logged {
        return;
    }
    log_checkpoint(run_dir, sessions, id, &mut p);
    let state = json!({
        "cwd": p.cwd,
        "repo": p.repo.as_ref().map(|(root, _)| root),
        "snapshot": p.repo.as_ref().map(|(_, s)| s),
        "after": after,
        "files": files,
    });
    if std::fs::write(p.store.join("state.json"), state.to_string()).is_ok() {
        crate::turn::record(
            run_dir,
            sessions,
            id,
            "checkpoint.files",
            json!({"turn": p.turn, "files": files}),
        );
    }
}

fn log_checkpoint(run_dir: &Path, sessions: &Sessions, id: &str, p: &mut Pending) {
    if p.logged {
        return;
    }
    p.logged = true;
    let (repo, snapshot) = match &p.repo {
        Some((root, snapshot)) => (json!(root), json!(snapshot)),
        None => (Value::Null, json!(p.store.join("before"))),
    };
    crate::turn::record(
        run_dir,
        sessions,
        id,
        "checkpoint",
        json!({"turn": p.turn, "snapshot": snapshot, "repo": repo}),
    );
}

/// `POST /sessions/{id}/turns/{turn}/undo` (or `/redo`, `redo` true): the
/// cwd-relative files written back, or the route's status and reason. The
/// caller holds the session (`Sessions::hold`), so no turn writes meanwhile.
pub fn undo(
    run_dir: &Path,
    sessions: &Sessions,
    id: &str,
    turn: &str,
    redo: bool,
) -> Result<Vec<String>, (u16, String)> {
    let none = || (404, "this turn has no checkpoint".to_string());
    if turn.is_empty()
        || !turn
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(none());
    }
    let store = run_dir.join("checkpoints").join(turn);
    let state: Value = std::fs::read_to_string(store.join("state.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .ok_or_else(none)?;
    let items = log::read(run_dir).map_err(|e| (500, format!("log unreadable: {e}")))?;
    let undone = items
        .iter()
        .rev()
        .find(|i| (i["item"] == "undo" || i["item"] == "redo") && i["data"]["turn"] == turn)
        .is_some_and(|i| i["item"] == "undo");
    if redo && !undone {
        return Err((409, "this turn is not undone".into()));
    }
    if !redo && undone {
        return Err((409, "this turn is already undone".into()));
    }
    let cwd = PathBuf::from(state["cwd"].as_str().unwrap_or_default());
    let files: Vec<String> = state["files"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if files.is_empty() {
        return Err((409, "this turn changed no files".into()));
    }
    if let Some(bad) = files
        .iter()
        .find(|f| relative(&cwd, f).as_deref() != Some(f.as_str()))
    {
        return Err((409, format!("{bad} is outside this session's folder")));
    }
    let (before, after) = match (state["snapshot"].as_str(), state["after"].as_str()) {
        (Some(before), Some(after)) if state["repo"].is_string() => {
            (Side::Git(before), Side::Git(after))
        }
        _ => (
            Side::Folder(store.join("before")),
            Side::Folder(store.join("after")),
        ),
    };
    let (from, to) = if redo {
        (&before, &after)
    } else {
        (&after, &before)
    };
    let gone = |e: String| (409, format!("the checkpoint is unreadable: {e}"));
    let mut plan = Vec::new();
    for rel in &files {
        if let Some(link) = linked_folder(&cwd, rel) {
            return Err((409, format!("{rel}: {link} is now a symlink")));
        }
        let expected = side(&cwd, from, rel).map_err(gone)?;
        let now = read(&cwd.join(rel)).map_err(|e| (409, format!("{rel}: {e}")))?;
        if now != expected {
            let since = if redo { "the undo" } else { "this turn" };
            return Err((409, format!("{rel} changed since {since}")));
        }
        let target = side(&cwd, to, rel).map_err(gone)?;
        if !cfg!(unix) && matches!(target, Some(Entry::Link(_))) {
            return Err((409, format!("{rel} is a symlink, which only Unix restores")));
        }
        plan.push((rel.as_str(), expected, target));
    }
    apply(&cwd, &plan).map_err(|e| (500, e))?;
    crate::turn::record(
        run_dir,
        sessions,
        id,
        if redo { "redo" } else { "undo" },
        json!({"turn": turn, "files": files}),
    );
    Ok(files)
}

/// Writes each planned `(path, now, target)`'s target, removals first so
/// a file can take the place of a folder they empty. On a failure the
/// files already written get their `now` back, and the error says whether
/// that left the folder as it was.
fn apply(cwd: &Path, plan: &[(&str, Option<Entry>, Option<Entry>)]) -> Result<(), String> {
    let mut order: Vec<_> = plan.iter().collect();
    order.sort_by_key(|(_, _, to)| to.is_some());
    for (i, (rel, _, to)) in order.iter().enumerate() {
        if let Err(e) = write(cwd, rel, to.as_ref()) {
            let stuck: Vec<&str> = order[..i]
                .iter()
                .rev()
                .filter(|(done, now, _)| write(cwd, done, now.as_ref()).is_err())
                .map(|(done, ..)| *done)
                .collect();
            return Err(if stuck.is_empty() {
                format!("{rel}: {e}; no file was changed")
            } else {
                format!("{rel}: {e}; {} could not be put back", stuck.join(", "))
            });
        }
    }
    Ok(())
}

/// `path` as a plain cwd-relative path with `/` separators, or `None` when
/// it leaves `cwd`, is empty, or reaches into a `.git` folder (in any
/// letter case, which names the same folder on Windows and macOS). On
/// Windows an absolute path matches `cwd` in any letter case and with or
/// without the `\\?\` prefix, since a delegated CLI may spell it either way.
fn relative(cwd: &Path, path: &str) -> Option<String> {
    let path = Path::new(path);
    let path = if path.is_absolute() {
        under(cwd, path)?
    } else {
        path
    };
    let mut parts = Vec::new();
    for c in path.components() {
        match c {
            Component::Normal(s) if !s.eq_ignore_ascii_case(".git") => {
                parts.push(s.to_str()?.to_string())
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// The first folder on `rel`'s way down from `cwd` that is a symlink, so an
/// undo never reads or writes through one to a file outside the folder.
fn linked_folder(cwd: &Path, rel: &str) -> Option<String> {
    let mut at = String::new();
    let (folders, _) = rel.rsplit_once('/')?;
    for part in folders.split('/') {
        if !at.is_empty() {
            at.push('/');
        }
        at.push_str(part);
        let meta = std::fs::symlink_metadata(cwd.join(&at));
        if meta.is_ok_and(|m| m.is_symlink()) {
            return Some(at);
        }
    }
    None
}

/// `path` below `cwd`, the rest of it.
fn under<'a>(cwd: &Path, path: &'a Path) -> Option<&'a Path> {
    if let Ok(rest) = path.strip_prefix(cwd) {
        return Some(rest);
    }
    if !cfg!(windows) {
        return None;
    }
    let letter = |c: Component| match c {
        Component::Prefix(p) => match p.kind() {
            std::path::Prefix::Disk(l) | std::path::Prefix::VerbatimDisk(l) => {
                Some(l.to_ascii_uppercase())
            }
            _ => None,
        },
        _ => None,
    };
    let mut rest = path.components();
    for want in cwd.components() {
        let got = rest.next()?;
        let same = match (letter(want), letter(got)) {
            (Some(a), Some(b)) => a == b,
            _ => want.as_os_str().eq_ignore_ascii_case(got.as_os_str()),
        };
        if !same {
            return None;
        }
    }
    Some(rest.as_path())
}

/// The file at `path`, `None` when there is none (a folder is none).
fn read(path: &Path) -> Result<Option<Entry>, String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(e) => return Err(e.to_string()),
    };
    if meta.is_symlink() {
        let target = std::fs::read_link(path).map_err(|e| e.to_string())?;
        return Ok(Some(Entry::Link(link_bytes(target))));
    }
    if meta.is_dir() {
        return Ok(None);
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    Ok(Some(Entry::File(bytes, is_exec(&meta))))
}

#[cfg(unix)]
fn is_exec(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn is_exec(_: &std::fs::Metadata) -> bool {
    false
}

#[cfg(unix)]
fn link_bytes(target: PathBuf) -> Vec<u8> {
    use std::os::unix::ffi::OsStringExt;
    target.into_os_string().into_vec()
}

#[cfg(not(unix))]
fn link_bytes(target: PathBuf) -> Vec<u8> {
    target.to_string_lossy().into_owned().into_bytes()
}

/// Puts `entry` at `root/rel` through a temporary file renamed into place,
/// or removes the file for `None` along with the folders that leaves empty.
fn write(root: &Path, rel: &str, entry: Option<&Entry>) -> std::io::Result<()> {
    let path = root.join(rel);
    let Some(entry) = entry else {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let mut dir = path.parent();
        while let Some(d) = dir.filter(|d| *d != root) {
            if std::fs::remove_dir(d).is_err() {
                break;
            }
            dir = d.parent();
        }
        return Ok(());
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.omnix-undo"));
    let _ = std::fs::remove_file(&tmp);
    let made = match entry {
        Entry::File(bytes, exec) => {
            std::fs::write(&tmp, bytes).and_then(|()| set_exec(&tmp, *exec))
        }
        Entry::Link(target) => symlink(target, &tmp),
    };
    let done = made.and_then(|()| std::fs::rename(&tmp, &path));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

#[cfg(unix)]
fn set_exec(path: &Path, exec: bool) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)?.permissions();
    let mode = perms.mode();
    perms.set_mode(if exec { mode | 0o111 } else { mode & !0o111 });
    std::fs::set_permissions(path, perms)
}

#[cfg(not(unix))]
fn set_exec(_: &Path, _: bool) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn symlink(target: &[u8], path: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), path)
}

#[cfg(not(unix))]
fn symlink(_: &[u8], _: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        ErrorKind::Unsupported,
        "a symlink is restored only on Unix",
    ))
}

/// `rel` as `side` holds it, `None` when absent there or a folder.
fn side(cwd: &Path, side: &Side, rel: &str) -> Result<Option<Entry>, String> {
    match side {
        Side::Folder(dir) => read(&dir.join(rel)),
        Side::Git(commit) => {
            let listed = git(cwd, &["ls-tree", commit, "--", rel], None)
                .ok_or_else(|| format!("{commit} is gone"))?;
            if listed.is_empty() {
                return Ok(None);
            }
            let mut fields = listed.split_whitespace();
            let (mode, kind) = (fields.next(), fields.next());
            // A folder is none, as `read` has it: a turn that swaps a file
            // for a folder lists both `x` and `x/y`.
            if kind == Some("tree") {
                return Ok(None);
            }
            if kind != Some("blob") {
                return Err(format!("{rel} is not a file in {commit}"));
            }
            let bytes = git_bytes(
                cwd,
                &["cat-file", "blob", &format!("{commit}:./{rel}")],
                None,
            )
            .ok_or_else(|| format!("{rel} is unreadable in {commit}"))?;
            Ok(Some(match mode {
                Some("120000") => Entry::Link(bytes),
                mode => Entry::File(bytes, cfg!(unix) && mode == Some("100755")),
            }))
        }
    }
}

/// Every file under `cwd` as it is now, but an untracked one larger than
/// `UNTRACKED_CAP`, added to the session's own index beside `store`: the
/// tree id. Each over-cap path is added to `big` and dropped from that
/// index, where an earlier snapshot may have left it under the cap, so the
/// tree never holds stale bytes for it.
fn tree(cwd: &Path, store: &Path, big: &mut BTreeSet<String>) -> Option<String> {
    let index = store.with_file_name("index");
    let others = git_bytes(
        cwd,
        &["ls-files", "--others", "--exclude-standard", "-z"],
        None,
    )?;
    let mut spec = b".\0".to_vec();
    let mut over = Vec::new();
    for rel in others.split(|b| *b == 0).filter(|f| !f.is_empty()) {
        let Ok(rel) = std::str::from_utf8(rel) else {
            continue;
        };
        let size = std::fs::symlink_metadata(cwd.join(rel)).map(|m| m.len());
        if size.is_ok_and(|len| len > UNTRACKED_CAP) {
            spec.extend_from_slice(b":(exclude,literal)");
            spec.extend_from_slice(rel.as_bytes());
            spec.push(0);
            over.extend_from_slice(rel.as_bytes());
            over.push(0);
            big.insert(rel.to_string());
        }
    }
    let list = store.with_file_name("pathspec");
    if !over.is_empty() {
        std::fs::write(&list, over).ok()?;
        let mut rm = command(cwd, Some(&index));
        rm.args(["rm", "--cached", "-f", "-q", "--ignore-unmatch"])
            .args(["--pathspec-file-nul", "--pathspec-from-file"])
            .arg(&list);
        run(rm)?;
    }
    std::fs::write(&list, spec).ok()?;
    let mut add = command(cwd, Some(&index));
    add.env("GIT_LITERAL_PATHSPECS", "0")
        .args(["add", "-A", "--pathspec-file-nul", "--pathspec-from-file"])
        .arg(&list);
    run(add)?;
    git(cwd, &["write-tree"], Some(&index))
}

/// A commit of `tree` over `parent`: a snapshot's id.
fn commit(cwd: &Path, tree: &str, parent: Option<&str>) -> Option<String> {
    let mut args = vec!["commit-tree", tree, "-m", "omnix checkpoint"];
    if let Some(parent) = parent {
        args.extend(["-p", parent]);
    }
    git(cwd, &args, None)
}

/// The cwd-relative paths that differ between two snapshots, but a nested
/// repository's gitlink (mode 160000), which moves when a command commits
/// inside it and which no undo can write back.
fn changed(cwd: &Path, from: &str, to: &str) -> Option<BTreeSet<String>> {
    let out = git_bytes(
        cwd,
        &[
            "diff",
            "--raw",
            "--relative",
            "--no-renames",
            "-z",
            from,
            to,
        ],
        None,
    )?;
    // `:<old mode> <new mode> <old id> <new id> <status>\0<path>\0` each.
    let mut fields = out.split(|b| *b == 0);
    let mut paths = BTreeSet::new();
    while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
        let gitlink = meta
            .split(|b| *b == b' ')
            .take(2)
            .any(|m| m.ends_with(b"160000"));
        if !gitlink {
            paths.insert(String::from_utf8_lossy(path).into_owned());
        }
    }
    Some(paths)
}

/// Git's empty tree, which every repo knows.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// `git_bytes`' stdout as trimmed text.
fn git(cwd: &Path, args: &[&str], index: Option<&Path>) -> Option<String> {
    git_bytes(cwd, args, index).map(|out| String::from_utf8_lossy(&out).trim().to_string())
}

/// Runs git in `cwd` and returns its stdout when it succeeds.
fn git_bytes(cwd: &Path, args: &[&str], index: Option<&Path>) -> Option<Vec<u8>> {
    let mut cmd = command(cwd, index);
    cmd.args(args);
    run(cmd)
}

/// Git in `cwd`. Given `index`, it runs on that index instead of the
/// repo's own, reading files raw (no autocrlf, no attributes, and on Unix
/// the real executable bit). Its identity is fixed, since a snapshot commit
/// needs one and the user may have none; pathspecs are literal, and no
/// optional lock is taken on the user's own index.
fn command(cwd: &Path, index: Option<&Path>) -> Command {
    let mut cmd = omnix::process::command("git");
    if let Some(index) = index {
        cmd.args(["-c", "core.autocrlf=false", "-c", "core.safecrlf=false"])
            .env("GIT_INDEX_FILE", index)
            .env("GIT_ATTR_SOURCE", EMPTY_TREE);
        if cfg!(unix) {
            cmd.args(["-c", "core.filemode=true"]);
        }
    }
    cmd.current_dir(cwd)
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_AUTHOR_NAME", "Omnix")
        .env("GIT_AUTHOR_EMAIL", "omnix@localhost")
        .env("GIT_COMMITTER_NAME", "Omnix")
        .env("GIT_COMMITTER_EMAIL", "omnix@localhost")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

/// `cmd`'s stdout when it succeeds.
fn run(mut cmd: Command) -> Option<Vec<u8>> {
    let out = cmd.output().ok()?;
    out.status.success().then_some(out.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_patch_names_every_file_it_writes() {
        let patch = "*** Begin Patch\n*** Update File: a.txt\n@@\n-x\n+y\n*** Add File: d/new.txt\n+z\n*** Delete File: c.txt\n*** End Patch\n";
        assert_eq!(
            writes("apply_patch", &json!({"patch": patch})).unwrap(),
            ["a.txt", "d/new.txt", "c.txt"]
        );
        assert_eq!(writes("read_file", &json!({"path": "a.txt"})), None);
    }

    #[test]
    fn a_path_leaving_the_folder_or_into_git_is_refused() {
        let cwd = Path::new("/w");
        assert_eq!(relative(cwd, "./d/a.txt").as_deref(), Some("d/a.txt"));
        assert_eq!(relative(cwd, "../a.txt"), None);
        assert_eq!(relative(cwd, ".git/config"), None);
        assert_eq!(relative(cwd, "d/.git/hooks/x"), None);
        assert_eq!(relative(cwd, ".GIT/config"), None);
        assert_eq!(relative(cwd, "d/.Git/hooks/x"), None);
        assert_eq!(relative(cwd, ""), None);
    }

    /// A delegated CLI may name the cwd with another drive letter case or
    /// the verbatim prefix; the path is still the turn's.
    #[cfg(windows)]
    #[test]
    fn an_absolute_windows_path_matches_the_cwd_in_any_case() {
        let cwd = Path::new(r"C:\Work\Repo");
        assert_eq!(
            relative(cwd, r"c:\work\repo\d\a.txt").as_deref(),
            Some("d/a.txt")
        );
        assert_eq!(
            relative(cwd, r"\\?\C:\Work\Repo\a.txt").as_deref(),
            Some("a.txt")
        );
        assert_eq!(relative(cwd, r"D:\Work\Repo\a.txt"), None);
        assert_eq!(relative(cwd, r"c:\work\other\a.txt"), None);
    }

    fn file(text: &str) -> Option<Entry> {
        Some(Entry::File(text.as_bytes().to_vec(), false))
    }

    #[test]
    fn a_failed_write_puts_back_the_files_already_written() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::write(cwd.join("a.txt"), "old").unwrap();
        // `f` is a file, so `f/g.txt` cannot be written.
        std::fs::write(cwd.join("f"), "in the way").unwrap();
        let plan = [
            ("a.txt", file("old"), file("new")),
            ("f/g.txt", None, file("x")),
        ];
        let err = apply(cwd, &plan).unwrap_err();
        assert!(
            err.contains("f/g.txt") && err.contains("no file was changed"),
            "{err}"
        );
        assert_eq!(std::fs::read_to_string(cwd.join("a.txt")).unwrap(), "old");
        assert_eq!(
            std::fs::read_to_string(cwd.join("f")).unwrap(),
            "in the way"
        );
        assert!(!cwd.join(".a.txt.omnix-undo").exists());
    }

    #[test]
    fn a_file_comes_back_where_the_turn_made_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::create_dir(cwd.join("x")).unwrap();
        std::fs::write(cwd.join("x/y"), "y").unwrap();
        let plan = [("x", None, file("was x")), ("x/y", file("y"), None)];
        apply(cwd, &plan).unwrap();
        assert_eq!(std::fs::read_to_string(cwd.join("x")).unwrap(), "was x");
    }

    /// A committed repo, a run folder and a session `s1` whose turn `t1`
    /// has begun its checkpoint.
    fn delegated_turn() -> (tempfile::TempDir, tempfile::TempDir, Sessions) {
        let repo = tempfile::tempdir().unwrap();
        let cwd = repo.path();
        std::fs::write(cwd.join("base.txt"), "base").unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", "-A"],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "b",
            ],
        ] {
            assert!(
                omnix::process::command("git")
                    .args(args)
                    .current_dir(cwd)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let run = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(run.path().to_path_buf());
        assert!(sessions.try_start_turn("s1"));
        sessions.set_turn("s1", "t1", Default::default());
        begin(run.path(), &sessions, "s1", cwd);
        (repo, run, sessions)
    }

    /// Finishes `s1`'s turn: the files `state.json` names, `None` when the
    /// turn kept no checkpoint.
    fn finished(run: &Path, sessions: &Sessions) -> Option<Vec<String>> {
        finish(run, sessions, "s1");
        let state = std::fs::read_to_string(run.join("checkpoints/t1/state.json")).ok()?;
        let state: Value = serde_json::from_str(&state).unwrap();
        Some(
            state["files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| f.as_str().unwrap().to_string())
                .collect(),
        )
    }

    /// Claude Code's step is the turn's from the previous step's result to
    /// its own result, so a command that wrote before its call line was
    /// handled still counts, and a file the user saves after it does not.
    #[test]
    fn a_claude_step_owns_what_changed_since_the_previous_step_closed() {
        let (repo, run, sessions) = delegated_turn();
        let (cwd, run) = (repo.path(), run.path());
        let step = |kind: &str, data: Value| delegated(run, &sessions, "s1", kind, &data);
        let path = cwd.join("a.txt");
        step(
            "tool.call",
            json!({"name": "Edit", "id": "e1", "input": {"file_path": path}}),
        );
        std::fs::write(&path, "edited").unwrap();
        step("tool.result", json!({"id": "e1"}));
        std::fs::write(cwd.join("b.txt"), "sed ran early").unwrap();
        step(
            "tool.call",
            json!({"name": "Bash", "id": "c1", "input": {}}),
        );
        step("tool.result", json!({"id": "c1"}));
        std::fs::write(cwd.join("after.txt"), "user").unwrap();
        std::fs::write(cwd.join("base.txt"), "user too").unwrap();
        assert_eq!(finished(run, &sessions).unwrap(), ["a.txt", "b.txt"]);
    }

    /// A codex step whose call arrives as it starts and whose result arrives
    /// once it finished owns what it wrote in between, however the provider
    /// splits its events.
    #[test]
    fn a_codex_step_split_into_call_and_result_owns_its_writes() {
        let (repo, run, sessions) = delegated_turn();
        let (cwd, run) = (repo.path(), run.path());
        let step = |kind: &str, data: Value| delegated(run, &sessions, "s1", kind, &data);
        step(
            "tool.call",
            json!({"name": "command_execution", "id": "x1", "input": {}}),
        );
        std::fs::write(cwd.join("config.toml"), "sed ran").unwrap();
        step("tool.result", json!({"id": "x1"}));
        std::fs::write(cwd.join("late.txt"), "user").unwrap();
        assert_eq!(finished(run, &sessions).unwrap(), ["config.toml"]);
    }

    /// An edit's named path is the turn's even when it landed before its
    /// window opened, and overlapping steps close one window at the last
    /// result.
    #[test]
    fn a_claude_edit_names_its_file_and_overlapping_steps_share_a_window() {
        let (repo, run, sessions) = delegated_turn();
        let (cwd, run) = (repo.path(), run.path());
        let step = |kind: &str, data: Value| delegated(run, &sessions, "s1", kind, &data);
        std::fs::write(cwd.join("e.txt"), "edited").unwrap();
        let path = cwd.join("e.txt");
        step(
            "tool.call",
            json!({"name": "Edit", "id": "e1", "input": {"file_path": path}}),
        );
        step(
            "tool.call",
            json!({"name": "Bash", "id": "c1", "input": {}}),
        );
        step("tool.result", json!({"id": "e1"}));
        std::fs::write(cwd.join("cmd.txt"), "made").unwrap();
        step("tool.result", json!({"id": "c1"}));
        std::fs::write(cwd.join("late.txt"), "user").unwrap();
        assert_eq!(finished(run, &sessions).unwrap(), ["cmd.txt", "e.txt"]);
    }

    /// Codex reports a step once it finished, its call and result together
    /// on `item.completed`, so its window reaches back to its previous step:
    /// a file the user saved inside it counts (the module's documented
    /// limit), one saved after the last step does not.
    #[test]
    fn a_codex_step_owns_what_changed_since_its_previous_step() {
        let (repo, run, sessions) = delegated_turn();
        let (cwd, run) = (repo.path(), run.path());
        let step = |kind: &str, data: Value| delegated(run, &sessions, "s1", kind, &data);
        std::fs::write(cwd.join("cmd.txt"), "made").unwrap();
        std::fs::write(cwd.join("inside.txt"), "user").unwrap();
        step(
            "tool.call",
            json!({"name": "command_execution", "id": "x1", "input": {}}),
        );
        step("tool.result", json!({"id": "x1"}));
        std::fs::write(cwd.join("late.txt"), "user").unwrap();
        assert_eq!(finished(run, &sessions).unwrap(), ["cmd.txt", "inside.txt"]);
    }

    /// A reader opens no window, so what the user saves during it is never
    /// the turn's, and a turn that wrote nothing keeps no checkpoint.
    #[test]
    fn a_reader_step_opens_no_window() {
        let (repo, run, sessions) = delegated_turn();
        let (cwd, run) = (repo.path(), run.path());
        let step = |kind: &str, data: Value| delegated(run, &sessions, "s1", kind, &data);
        step(
            "tool.call",
            json!({"name": "Read", "id": "r1", "input": {}}),
        );
        std::fs::write(cwd.join("user.txt"), "user").unwrap();
        step("tool.result", json!({"id": "r1"}));
        assert_eq!(finished(run, &sessions), None);
    }

    /// `agent_wait` only reads a child's state, so a file the
    /// user saves while it waits is never the turn's.
    #[test]
    fn an_agent_wait_opens_no_window() {
        let (repo, run, sessions) = delegated_turn();
        let (cwd, run) = (repo.path(), run.path());
        around(
            run,
            &sessions,
            "s1",
            "agent_wait",
            &json!({"id": "c1"}),
            || {
                std::fs::write(cwd.join("user.txt"), "user").unwrap();
            },
        );
        assert_eq!(finished(run, &sessions), None);
    }
}

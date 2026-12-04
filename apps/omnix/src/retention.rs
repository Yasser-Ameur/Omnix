//! Run folder retention: at boot, `[server] keep_days` and
//! `keep_bytes` bound `<home>/runs`. Only a session that was archived, is
//! not pinned, runs no turn, waits on no approval and has no goal, best of
//! N group or loop still to run goes, and its whole family of child
//! sessions with it, so a parent is never left without its children nor a
//! child without its parent (a child whose parent is gone is a family of
//! its own). A family goes the way `DELETE /sessions/{id}` sends it
//! (`Sessions::tombstone_if`, then `serve::cleanup_deleted`: SessionEnd, the
//! worktrees that were applied, the folders), so a folder a Windows handle
//! holds lands in `deleted-runs` and goes at the next boot. A worktree whose
//! work was never applied is kept and listed, never discarded.
//!
//! Age is the newer of the log's and `flags.json`'s modified time, so
//! archiving an old session today starts its grace period over. The plan is
//! read first and acted on later; the recheck runs under the tombstone's
//! own lock, so a session pinned, unarchived or written to in between
//! stays. A session touched since the process started stays whatever the
//! cap says, and the cap never takes a family touched within a day, since
//! `omnix resume` may have just opened it. `keep_bytes` counts the whole
//! `runs` folder (indexes included) but frees only whole
//! families.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use crate::serve::ServeState;
use crate::session::Force;

static START: std::sync::OnceLock<SystemTime> = std::sync::OnceLock::new();

/// The moment this process started, taken the first time it is asked (the
/// top of `serve::run` asks, before any listener or plugin boots).
pub fn mark_start() -> SystemTime {
    *START.get_or_init(SystemTime::now)
}

/// The cap never takes a family touched within this long, whatever the
/// process start, so a session being reopened or just archived is safe.
const CAP_FLOOR: Duration = Duration::from_secs(24 * 60 * 60);

/// What a sweep removed.
#[derive(Debug, Default, PartialEq)]
pub struct Report {
    /// Every session id removed, children included.
    pub deleted: Vec<String>,
    pub bytes: u64,
    /// Worktrees of removed sessions that were kept because their work was
    /// never applied: `{id, path, branch}`.
    pub kept: Vec<Value>,
}

/// One top level session and its children, as the plan saw them.
struct Family {
    ids: Vec<String>,
    /// Each member's stamp when the plan was read.
    seen: Vec<(String, SystemTime)>,
    age: SystemTime,
}

/// Bytes under `dir`, every file of every folder.
pub fn dir_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(|e| e.ok())
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_bytes(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// When a session last changed: the newer of its log's and its flags file's
/// time; the folder's own when it has neither.
fn stamp(dir: &Path) -> SystemTime {
    let log = modified(&dir.join(omnix::log::FILE_NAME));
    let flags = modified(&dir.join(crate::goals::flags::FILE));
    log.max(flags)
        .or_else(|| modified(dir))
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Work a boot starts driving from `flags.json` (`goals::boot`): an active
/// goal, a best of N group with no result, a loop still active.
pub(crate) fn work_left(dir: &Path) -> bool {
    let flags = crate::goals::flags::read(dir);
    flags.get("goal").is_some_and(|g| g["state"] == "active")
        || flags.get("best_of").is_some_and(|b| b["done"] == false)
        || flags
            .get("loops")
            .and_then(Value::as_array)
            .is_some_and(|l| l.iter().any(|l| l["state"] == "active"))
}

/// A flag of `flags.json` as the disk holds it now.
fn flag(dir: &Path, key: &str) -> bool {
    crate::goals::flags::read(dir).get(key) == Some(&Value::Bool(true))
}

/// The families that may go, oldest first: a top level session that is
/// archived, whose family holds no pinned, running, parked or busy session
/// and was not touched at or after `since`.
fn removable(state: &ServeState, since: SystemTime) -> Vec<Family> {
    let rows = state.sessions.list_rows();
    let runs = state.home.join("runs");
    let held = |row: &Value| {
        row["pinned"] == true
            || row["running"] == true
            || row["awaiting"] == true
            || work_left(&runs.join(row["id"].as_str().unwrap_or_default()))
    };
    let has_row = |id: &str| rows.iter().any(|r| r["id"] == id);
    let mut families = Vec::new();
    for row in &rows {
        let Some(top) = row["id"].as_str() else {
            continue;
        };
        let orphan = row["parent"].as_str().is_some_and(|p| !has_row(p));
        if !(row["parent"].is_null() || orphan) || row["archived"] != true {
            continue;
        }
        let mut ids = vec![top.to_string()];
        let mut next = 0;
        while next < ids.len() {
            for child in &rows {
                if child["parent"] == ids[next].as_str()
                    && let Some(id) = child["id"].as_str()
                    && !ids.iter().any(|i| i == id)
                {
                    ids.push(id.to_string());
                }
            }
            next += 1;
        }
        let kept = ids.iter().any(|id| {
            rows.iter()
                .find(|r| r["id"] == id.as_str())
                .is_none_or(held)
        });
        if kept {
            continue;
        }
        let seen: Vec<(String, SystemTime)> = ids
            .iter()
            .map(|id| (id.clone(), stamp(&runs.join(id))))
            .collect();
        let age = seen
            .iter()
            .map(|(_, t)| *t)
            .max()
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if age >= since {
            continue;
        }
        families.push(Family { ids, seen, age });
    }
    families.sort_by_key(|f| f.age);
    families
}

/// Removes the families past `keep_days` days (0 never), then more, oldest
/// first, while `<home>/runs` is over `keep_bytes` (0 no cap). `now` and
/// `since` (the process start) are parameters so a test sets the clocks.
pub fn sweep(
    state: &Arc<ServeState>,
    keep_days: u64,
    keep_bytes: u64,
    now: SystemTime,
    since: SystemTime,
) -> Report {
    let plan = removable(state, since);
    sweep_plan(state, plan, keep_days, keep_bytes, now)
}

fn sweep_plan(
    state: &Arc<ServeState>,
    plan: Vec<Family>,
    keep_days: u64,
    keep_bytes: u64,
    now: SystemTime,
) -> Report {
    let runs = state.home.join("runs");
    let cutoff = (keep_days > 0)
        .then(|| now.checked_sub(Duration::from_secs(keep_days.saturating_mul(86_400))))
        .flatten();
    // The walk over every folder is paid only for a cap.
    let mut total = if keep_bytes > 0 { dir_bytes(&runs) } else { 0 };
    let mut report = Report::default();
    // Oldest first: once one is neither past the age nor needed to fit the
    // cap, every later one is younger and the same.
    for family in plan {
        let aged = cutoff.is_some_and(|c| family.age < c);
        let over = keep_bytes > 0
            && total > keep_bytes
            && now.checked_sub(CAP_FLOOR).is_none_or(|f| family.age < f);
        if !aged && !over {
            break;
        }
        // Rechecked under the tombstone's lock against the disk as it is
        // now: nothing pinned, unarchived, written or given work since.
        let unchanged = || {
            family.seen.iter().all(|(id, t)| {
                let dir = runs.join(id);
                stamp(&dir) == *t && !flag(&dir, "pinned") && !work_left(&dir)
            }) && flag(&runs.join(&family.ids[0]), "archived")
        };
        // The writers' lock first (goals, loops and flags are written under
        // it), so none lands between the recheck and the tombstone.
        let tombstoned = {
            let _writers = crate::goals::flags::lock();
            state
                .sessions
                .tombstone_if(&family.ids, Force::No, &unchanged)
        };
        if tombstoned.is_err() {
            continue;
        }
        let bytes: u64 = family.ids.iter().map(|id| dir_bytes(&runs.join(id))).sum();
        report
            .kept
            .extend(crate::serve::cleanup_deleted(state, &family.ids, false));
        total = total.saturating_sub(bytes);
        report.bytes += bytes;
        report.deleted.extend(family.ids);
    }
    report
}

/// `<home>/retention.json`: the last sweep, for the doctor row.
const LAST_FILE: &str = "retention.json";

/// The last sweep as `{at, deleted, bytes, kept}`, when one ran.
pub fn last(home: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(home.join(LAST_FILE)).ok()?).ok()
}

/// Boot: the sweep `[server]` asks for, off the accept loop, with the one
/// log line and the record the doctor row reads (a desktop spawned server
/// hides its stdout).
pub fn boot(state: &Arc<ServeState>) {
    let (days, bytes) = (state.cfg.server.keep_days, state.cfg.server.keep_bytes);
    if days == 0 && bytes == 0 {
        return;
    }
    let state = state.clone();
    let since = mark_start();
    tokio::task::spawn_blocking(move || {
        let report = sweep(&state, days, bytes, SystemTime::now(), since);
        println!(
            "omnix serve: retention removed {} run folder(s), {} byte(s)",
            report.deleted.len(),
            report.bytes
        );
        for kept in &report.kept {
            println!(
                "omnix serve: retention kept the unapplied worktree {} (branch {}) of {}",
                kept["path"], kept["branch"], kept["id"]
            );
        }
        let at = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let record = json!({"at": at, "deleted": report.deleted.len(), "bytes": report.bytes, "kept": report.kept});
        // A temporary file renamed over the old one, as `flags.json` is.
        let tmp = state.home.join(format!("{LAST_FILE}.tmp"));
        if std::fs::write(&tmp, record.to_string()).is_ok()
            && std::fs::rename(&tmp, state.home.join(LAST_FILE)).is_err()
        {
            let _ = std::fs::remove_file(&tmp);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Flag;
    use serde_json::json;

    const DAY: u64 = 24 * 60 * 60;

    fn make(state: &Arc<ServeState>, days_old: u64, archived: bool) -> String {
        let id = state
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        if archived {
            state.sessions.set_flag(&id, Flag::Archived(true)).unwrap();
        }
        age(state, &id, days_old);
        id
    }

    /// A moment after every fixture, so no session reads as touched since
    /// the process started.
    fn later() -> SystemTime {
        SystemTime::now() + Duration::from_secs(3600)
    }

    /// The log's and the flags file's times, both set `days_old` days back.
    fn age(state: &Arc<ServeState>, id: &str, days_old: u64) {
        let dir = state.home.join("runs").join(id);
        for name in [omnix::log::FILE_NAME, "flags.json"] {
            if let Ok(file) = std::fs::OpenOptions::new().write(true).open(dir.join(name)) {
                file.set_modified(SystemTime::now() - Duration::from_secs(days_old * DAY))
                    .unwrap();
            }
        }
    }

    fn put_flags(state: &Arc<ServeState>, id: &str, flags: Value) {
        std::fs::write(
            state.home.join("runs").join(id).join("flags.json"),
            flags.to_string(),
        )
        .unwrap();
    }

    fn gone(state: &Arc<ServeState>, id: &str) -> bool {
        state.sessions.is_deleted(id) && !state.home.join("runs").join(id).exists()
    }

    #[test]
    fn an_old_archived_session_goes_and_the_report_counts_it() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let old = make(&state, 120, true);
        let bytes = dir_bytes(&home.path().join("runs").join(&old));
        let report = sweep(&state, 90, 0, SystemTime::now(), later());
        assert!(gone(&state, &old));
        assert_eq!(report.deleted, vec![old]);
        assert_eq!(report.bytes, bytes);
        assert!(bytes > 0);
    }

    #[test]
    fn a_young_a_pinned_an_unarchived_and_a_zero_keep_days_session_stay() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let young = make(&state, 10, true);
        let pinned = make(&state, 120, true);
        state
            .sessions
            .set_flag(&pinned, Flag::Pinned(true))
            .unwrap();
        let open = make(&state, 120, false);
        let report = sweep(&state, 90, 0, SystemTime::now(), later());
        assert_eq!(report, Report::default());
        for id in [&young, &pinned, &open] {
            assert!(home.path().join("runs").join(id).exists());
        }
        let old = make(&state, 400, true);
        assert_eq!(
            sweep(&state, 0, 0, SystemTime::now(), later()),
            Report::default()
        );
        assert!(home.path().join("runs").join(&old).exists());
    }

    #[test]
    fn a_running_and_a_parked_session_stay_however_old() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let running = make(&state, 120, true);
        assert!(state.sessions.try_start_turn(&running));
        let parked = make(&state, 120, true);
        omnix::log::append_item(
            &home.path().join("runs").join(&parked),
            "approval.needed",
            json!({"approval_id": "a1", "tool_call_id": "c1", "name": "apply_patch", "input": {}}),
        )
        .unwrap();
        age(&state, &parked, 120);
        assert_eq!(state.sessions.row(&parked).unwrap()["awaiting"], true);
        assert_eq!(
            sweep(&state, 90, 0, SystemTime::now(), later()),
            Report::default()
        );
        for id in [&running, &parked] {
            assert!(home.path().join("runs").join(id).exists());
            assert!(!state.sessions.is_deleted(id));
        }
    }

    #[test]
    fn a_family_with_a_pinned_child_stays_whole() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let parent = make(&state, 120, true);
        let child = state
            .sessions
            .create_session("default", None, &[], Some(&parent), "agent", None, None)
            .unwrap();
        state.sessions.set_flag(&child, Flag::Pinned(true)).unwrap();
        age(&state, &child, 120);
        assert_eq!(
            sweep(&state, 90, 0, SystemTime::now(), later()),
            Report::default()
        );
        assert!(home.path().join("runs").join(&parent).exists());
        assert!(home.path().join("runs").join(&child).exists());
    }

    #[test]
    fn keep_bytes_removes_the_oldest_first_until_the_folder_fits() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let ids: Vec<String> = [30, 20, 10]
            .iter()
            .map(|days| {
                let id = make(&state, *days, true);
                std::fs::write(
                    home.path().join("runs").join(&id).join("pad"),
                    vec![0u8; 10_000],
                )
                .unwrap();
                id
            })
            .collect();
        let total = dir_bytes(&home.path().join("runs"));
        // Room for two of the three: only the oldest goes.
        let report = sweep(&state, 0, total - 5_000, SystemTime::now(), later());
        assert_eq!(report.deleted, vec![ids[0].clone()]);
        assert!(gone(&state, &ids[0]));
        assert!(!gone(&state, &ids[1]) && !gone(&state, &ids[2]));
        // Under the cap already: nothing more.
        assert_eq!(
            sweep(&state, 0, total, SystemTime::now(), later()),
            Report::default()
        );
    }

    /// Archiving an old session today starts its grace period over.
    #[test]
    fn archiving_an_old_session_today_gives_it_a_fresh_grace_period() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let id = make(&state, 400, false);
        state.sessions.set_flag(&id, Flag::Archived(true)).unwrap();
        assert_eq!(
            sweep(&state, 90, 0, SystemTime::now(), later()),
            Report::default()
        );
        assert!(home.path().join("runs").join(&id).exists());
    }

    /// An active goal, an unfinished best of N group and an active loop are
    /// work `goals::boot` starts driving right after the sweep is spawned.
    #[test]
    fn a_session_with_a_goal_a_best_of_group_or_a_loop_still_to_run_stays() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let flags = [
            json!({"archived": true, "goal": {"state": "active"}}),
            json!({"archived": true, "best_of": {"done": false}}),
            json!({"archived": true, "loops": [{"state": "ended"}, {"state": "active"}]}),
        ];
        let ids: Vec<String> = flags
            .iter()
            .map(|f| {
                let id = make(&state, 200, true);
                put_flags(&state, &id, f.clone());
                age(&state, &id, 200);
                id
            })
            .collect();
        let done = make(&state, 200, true);
        put_flags(
            &state,
            &done,
            json!({"archived": true, "goal": {"state": "met"}, "loops": [{"state": "ended"}]}),
        );
        age(&state, &done, 200);
        let report = sweep(&state, 90, 0, SystemTime::now(), later());
        assert_eq!(report.deleted, vec![done]);
        for id in &ids {
            assert!(home.path().join("runs").join(id).exists(), "{id}");
        }
    }

    /// A session touched after the process started is never swept, not
    /// even to fit `keep_bytes`: `omnix resume` may have just opened it.
    #[test]
    fn a_session_touched_since_the_process_started_is_skipped() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let id = make(&state, 2, true);
        let before = SystemTime::now() - Duration::from_secs(3 * DAY);
        assert_eq!(
            sweep(&state, 0, 1, SystemTime::now(), before),
            Report::default()
        );
        assert!(home.path().join("runs").join(&id).exists());
        assert_eq!(
            sweep(&state, 0, 1, SystemTime::now(), later()).deleted,
            vec![id]
        );
    }

    /// The plan is read first and acted on later; whatever changed in
    /// between (pinned, unarchived, a resumed log) saves the session.
    #[test]
    fn a_session_changed_after_the_plan_was_read_is_not_deleted() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let pinned = make(&state, 200, true);
        let unarchived = make(&state, 200, true);
        let resumed = make(&state, 200, true);
        let plain = make(&state, 200, true);
        let plan = removable(&state, later());
        assert_eq!(plan.len(), 4);
        state
            .sessions
            .set_flag(&pinned, Flag::Pinned(true))
            .unwrap();
        state
            .sessions
            .set_flag(&unarchived, Flag::Archived(false))
            .unwrap();
        omnix::log::append_item(
            &home.path().join("runs").join(&resumed),
            "user",
            json!({"text": "back again"}),
        )
        .unwrap();
        let report = sweep_plan(&state, plan, 90, 0, SystemTime::now());
        assert_eq!(report.deleted, vec![plain]);
        for id in [&pinned, &unarchived, &resumed] {
            assert!(home.path().join("runs").join(id).exists(), "{id}");
            assert!(!state.sessions.is_deleted(id));
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = omnix::process::command("git")
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A session in a git worktree: the repo, the worktree folder and the
    /// session id.
    fn with_worktree(
        state: &Arc<ServeState>,
        base: &Path,
        applied: bool,
    ) -> (std::path::PathBuf, std::path::PathBuf, String) {
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let base_commit = git(&repo, &["rev-parse", "HEAD"]);
        let tree = base.join("wt");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt-branch",
                tree.to_str().unwrap(),
            ],
        );
        let id = make(state, 200, true);
        let dir = state.home.join("runs").join(&id);
        let log = std::fs::read_to_string(dir.join(omnix::log::FILE_NAME)).unwrap();
        let mut lines: Vec<Value> = log
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let session = lines.iter_mut().find(|l| l["item"] == "session").unwrap();
        session["data"]["worktree"] = json!({
            "path": tree, "branch": "wt-branch", "base": "main",
            "base_commit": base_commit, "repo": repo,
        });
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        std::fs::write(dir.join(omnix::log::FILE_NAME), text.join("\n") + "\n").unwrap();
        let mut flags = json!({"archived": true});
        if applied {
            flags["worktree_applied"] = json!({"tip": git(&repo, &["rev-parse", "wt-branch"])});
        }
        put_flags(state, &id, flags);
        age(state, &id, 200);
        // The fixture rewrote the log under the row cache; one listing
        // refreshes it, as a restart would.
        state.sessions.list_rows();
        (repo, tree, id)
    }

    /// The sweep does what a DELETE does: an applied worktree and its branch
    /// go with the session.
    #[test]
    fn an_applied_worktree_and_its_branch_go_with_the_swept_session() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(&home.path().join("home"));
        let (repo, tree, id) = with_worktree(&state, home.path(), true);
        let report = sweep(&state, 90, 0, SystemTime::now(), later());
        assert_eq!(report.deleted, vec![id]);
        assert!(report.kept.is_empty());
        assert!(!tree.exists(), "the worktree folder leaked");
        assert!(git(&repo, &["branch", "--list", "wt-branch"]).is_empty());
    }

    /// Work that was never applied is kept and listed, never discarded.
    #[test]
    fn an_unapplied_worktree_is_kept_and_listed() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(&home.path().join("home"));
        let (repo, tree, id) = with_worktree(&state, home.path(), false);
        let report = sweep(&state, 90, 0, SystemTime::now(), later());
        assert_eq!(report.deleted, vec![id.clone()]);
        assert_eq!(report.kept.len(), 1);
        assert_eq!(report.kept[0]["id"], id.as_str());
        assert!(tree.exists());
        assert!(!git(&repo, &["branch", "--list", "wt-branch"]).is_empty());
    }

    /// The cap has an age floor: a family touched in the last day is never
    /// deleted to fit `keep_bytes`, whenever the process started.
    #[test]
    fn keep_bytes_never_takes_a_session_touched_within_a_day() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        // Touched 60 seconds ago, archived today with a log from long ago.
        let recent = make(&state, 0, true);
        let archived_today = make(&state, 200, false);
        state
            .sessions
            .set_flag(&archived_today, Flag::Archived(true))
            .unwrap();
        let report = sweep(&state, 90, 1, SystemTime::now(), later());
        assert_eq!(report, Report::default());
        for id in [&recent, &archived_today] {
            assert!(home.path().join("runs").join(id).exists(), "{id}");
        }
    }

    /// The process start is taken once, at the top of `serve::run`.
    #[test]
    fn the_process_start_is_marked_once() {
        let first = mark_start();
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(mark_start(), first);
    }

    /// A pin that returned Ok keeps its session, however the sweep and the
    /// pins interleave: the tombstone's recheck and `update_flags` share the
    /// flags lock, so a pin lands wholly before the recheck (and the session
    /// stays) or after the tombstone (and the pin is refused).
    #[test]
    fn a_pin_that_succeeded_is_never_followed_by_the_sessions_removal() {
        const SESSIONS: usize = 1000;
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let ids: Vec<String> = (0..SESSIONS).map(|_| make(&state, 200, true)).collect();
        // The plan is read before the pins start, so they race the deletes.
        let plan = removable(&state, later());
        let pinned = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for chunk in ids.chunks(SESSIONS / 4) {
                let (state, pinned) = (&state, &pinned);
                scope.spawn(move || {
                    for id in chunk {
                        if state.sessions.set_flag(id, Flag::Pinned(true)).is_ok() {
                            pinned.lock().unwrap().push(id.clone());
                        }
                    }
                });
            }
            let state = &state;
            scope.spawn(move || {
                sweep_plan(state, plan, 90, 0, SystemTime::now());
            });
        });
        let pinned = pinned.into_inner().unwrap();
        let lost: Vec<&String> = pinned
            .iter()
            .filter(|id| gone(&state, id) || !home.path().join("runs").join(id).exists())
            .collect();
        assert!(
            lost.is_empty(),
            "{} of {} pinned sessions lost",
            lost.len(),
            pinned.len()
        );
    }

    /// A goal that `goals::set` accepted keeps its session, however the
    /// sweep and the writes interleave: the sweep holds the flags writer
    /// lock around its recheck and the tombstone, and `set` checks for a
    /// deletion inside that lock.
    #[test]
    fn a_goal_that_was_set_is_never_followed_by_the_sessions_removal() {
        const SESSIONS: usize = 1000;
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let ids: Vec<String> = (0..SESSIONS).map(|_| make(&state, 200, true)).collect();
        let plan = removable(&state, later());
        let accepted = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for chunk in ids.chunks(SESSIONS / 4) {
                let (state, accepted) = (&state, &accepted);
                scope.spawn(move || {
                    for id in chunk {
                        let goal = json!({"text": "ship it", "round": 0, "max_rounds": 1,
                            "idle_limit_secs": 60, "state": "active", "reason": null});
                        if crate::goals::set(state, id, goal, Value::Null).is_ok() {
                            accepted.lock().unwrap().push(id.clone());
                        }
                    }
                });
            }
            let state = &state;
            scope.spawn(move || {
                sweep_plan(state, plan, 90, 0, SystemTime::now());
            });
        });
        let accepted = accepted.into_inner().unwrap();
        let lost: Vec<&String> = accepted
            .iter()
            .filter(|id| gone(&state, id) || !home.path().join("runs").join(id).exists())
            .collect();
        assert!(
            lost.is_empty(),
            "{} of {} goals lost their session",
            lost.len(),
            accepted.len()
        );
    }

    /// Archiving writes its own keys into `flags.json` and leaves every
    /// another feature's (`goal`, `loops`, ...) as they were, so the goal guard
    /// still holds the session afterwards.
    #[test]
    fn archiving_keeps_the_goal_key_and_the_sweep_keeps_the_session() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let id = make(&state, 0, false);
        let dir = home.path().join("runs").join(&id);
        crate::goals::flags::update(&dir, |f| {
            f.insert("goal".into(), json!({"state": "active", "text": "x"}));
        })
        .unwrap();
        state.sessions.set_flag(&id, Flag::Archived(true)).unwrap();
        let flags = crate::goals::flags::read(&dir);
        assert_eq!(flags["goal"]["state"], "active", "{flags:?}");
        assert_eq!(flags["archived"], true);
        age(&state, &id, 200);
        assert_eq!(
            sweep(&state, 90, 0, SystemTime::now(), later()),
            Report::default()
        );
        assert!(dir.exists());
    }

    /// A goal posted on a session deleted mid request answers 404 as the
    /// loops route does, never a 500.
    #[test]
    fn a_goal_posted_on_a_deleted_session_is_a_404() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let id = make(&state, 200, true);
        state
            .sessions
            .tombstone(std::slice::from_ref(&id), Force::No)
            .unwrap();
        let body = br#"{"text": "ship it"}"#;
        let resp = crate::goals::post_route(&state, &id, body, &crate::remote::Principal::Loopback);
        assert_eq!(resp.status, 404, "{}", String::from_utf8_lossy(&resp.body));
        assert!(String::from_utf8_lossy(&resp.body).contains("no such session"));
    }

    /// A flags file that does not parse is left alone and the flag write
    /// fails, as the goals writers do.
    #[test]
    fn a_flag_write_on_a_corrupt_flags_file_fails_and_leaves_it() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let id = make(&state, 0, false);
        let file = home.path().join("runs").join(&id).join("flags.json");
        std::fs::write(&file, "{not json").unwrap();
        assert!(state.sessions.set_flag(&id, Flag::Pinned(true)).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{not json");
    }

    /// A goal or loop on a session already tombstoned answers 404 and
    /// writes nothing: `flags.json` keeps its bytes while the folder is
    /// still there, and no write is tried once the folder is gone.
    #[test]
    fn a_goal_or_loop_on_a_deleted_session_is_a_404_and_writes_nothing() {
        let goal = br#"{"text": "ship it"}"#;
        let looped = br#"{"interval_secs": 60, "prompt": "again"}"#;
        let who = crate::remote::Principal::Loopback;
        for folder_gone in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let state = crate::serve::delete_tests::state(home.path());
            let id = make(&state, 200, true);
            let file = home.path().join("runs").join(&id).join("flags.json");
            let before = std::fs::read(&file).unwrap();
            state
                .sessions
                .tombstone(std::slice::from_ref(&id), Force::No)
                .unwrap();
            if folder_gone {
                state.sessions.remove_folder(&id);
            }
            let resp = crate::goals::post_route(&state, &id, goal, &who);
            assert_eq!(
                resp.status,
                404,
                "goal: {}",
                String::from_utf8_lossy(&resp.body)
            );
            let resp = crate::loops::post_route(&state, &id, looped, &who);
            assert_eq!(
                resp.status,
                404,
                "loop: {}",
                String::from_utf8_lossy(&resp.body)
            );
            if !folder_gone {
                assert_eq!(
                    std::fs::read(&file).unwrap(),
                    before,
                    "flags.json rewritten"
                );
            }
        }
    }
}

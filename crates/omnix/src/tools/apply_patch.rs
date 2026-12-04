//! `apply_patch {patch}`: file mutation, not parallel safe. Codex's patch
//! format: `*** Begin Patch`, one `*** Add File:`, `*** Update File:` or
//! `*** Delete File:` section per file, an `*** Update File:` optionally
//! renamed by a `*** Move to: <path>` line right under it, `@@` hunk
//! markers are accepted and ignored as context labels, body lines are ` `
//! context, `-` removed or `+` added, `*** End Patch` closes it. One file
//! per hunk, and never a path outside the root or into `.git`. The result
//! is `{applied, deleted, replaced}`: every path changed, a deleted one
//! included, each deleted file with the lines it held, so a client can
//! count a deletion's `-N`, and each Add or Move to destination that
//! overwrote a file already there (never one an earlier Add of the same
//! patch created), so a client never reads it as a file the turn created
//! and never hides the destination's lost file. Every section is checked
//! and computed before the first write, so a patch refused anywhere (a
//! stale hunk, a bad path) touches nothing. An updated or moved file keeps
//! its line ending (the one most of its lines use, a tie going to the
//! first line's), its last line ending or the lack of one, and its UTF-8
//! byte order mark ([`Form`]); a new file takes the patch's own ending.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::model::ToolOutcome;
use crate::tools::sandbox::{self, Mode, Policy};

use super::{is_inside_dot_git, resolve};

/// The tool's one description, for the API routes' spec and the MCP
/// bridge alike, so a claude_code session learns the rename too.
pub const DESCRIPTION: &str = "Applies a patch in Codex's patch format: add, update or delete one file per hunk; `*** Move to: <path>` right under an `*** Update File:` line renames that file.";

enum Section {
    Add {
        path: String,
        lines: Vec<String>,
    },
    Update {
        path: String,
        move_to: Option<String>,
        hunks: Vec<Hunk>,
    },
    Delete {
        path: String,
    },
}

/// One `@@` hunk: `before` is the context-and-removed lines in the order
/// they must appear in the file, `after` is context-and-added, so applying a
/// hunk is finding `before` as a contiguous run and replacing it with
/// `after`.
struct Hunk {
    before: Vec<String>,
    after: Vec<String>,
}

pub fn call(root: &Path, args: &Value) -> ToolOutcome {
    call_with(root, args, None)
}

/// [`call`] under the session's sandbox `policy`: refused
/// whole under `read-only`, and under `workspace-write` refused for a path
/// in a protected folder, reached through a link or not; a call's
/// `sandbox` escalation, once allowed, widens it for this call alone.
pub fn call_with(root: &Path, args: &Value, policy: Option<&Policy>) -> ToolOutcome {
    let policy = match policy.map(|p| sandbox::call_policy(p, args)).transpose() {
        Ok(p) => p,
        Err(reason) => return ToolOutcome::Denied(reason),
    };
    if policy.as_ref().is_some_and(|p| p.mode == Mode::ReadOnly) {
        return ToolOutcome::Denied(format!(
            "{}: apply_patch writes nothing under read-only. If this edit must happen, call it again with \"sandbox\": \"workspace-write\" and a \"justification\", which asks the user.",
            sandbox::blocked(Mode::ReadOnly)
        ));
    }
    let Some(patch) = args.get("patch").and_then(Value::as_str) else {
        return ToolOutcome::Denied("`apply_patch` needs a `patch`".into());
    };
    let sections = match parse(patch) {
        Ok(s) => s,
        Err(e) => return ToolOutcome::Denied(format!("cannot parse patch: {e}")),
    };
    if sections.is_empty() {
        return ToolOutcome::Denied(
            "patch has no `Add File`, `Update File` or `Delete File` section".into(),
        );
    }

    // Every section is checked and computed before the first write, as
    // Codex does, so a patch refused anywhere touches nothing. `pending`
    // holds each path's content as the sections before it left it (`None`
    // once deleted or moved away), so two sections on one file chain.
    let mut pending: HashMap<PathBuf, Option<Text>> = HashMap::new();
    let new_form = Form::of_patch(patch);
    let mut steps = Vec::new();
    let mut deleted = Vec::new();
    // Each Add or Move to destination that overwrites a file already
    // there, so a client reads the Add as an edit, never as a file the turn
    // created, and a move as losing the destination's own file. `fresh`
    // holds the paths whose pending content an Add of this patch created,
    // which no later section counts as a file already there.
    let mut replaced = Vec::new();
    let mut fresh: HashSet<PathBuf> = HashSet::new();
    let overwrites = |pending: &HashMap<PathBuf, Option<Text>>,
                      fresh: &HashSet<PathBuf>,
                      path: &PathBuf| match pending.get(path) {
        Some(held) => held.is_some() && !fresh.contains(path),
        None => path.is_file(),
    };
    for section in &sections {
        let rel = match section {
            Section::Add { path, .. } | Section::Update { path, .. } | Section::Delete { path } => {
                path
            }
        };
        let resolved = match resolve_for_write(root, rel) {
            Ok(p) => p,
            Err(reason) => return ToolOutcome::Denied(reason),
        };
        if let Some(reason) = protected(policy.as_ref(), root, rel, &resolved) {
            return ToolOutcome::Denied(reason);
        }
        match section {
            Section::Add { lines, .. } => {
                if overwrites(&pending, &fresh, &resolved) {
                    replaced.push(rel.clone());
                    fresh.remove(&resolved);
                } else {
                    fresh.insert(resolved.clone());
                }
                let added = Text {
                    lines: lines.clone(),
                    form: new_form,
                };
                steps.push(Step::Write {
                    name: rel.clone(),
                    out: resolved.clone(),
                    text: added.render(),
                });
                pending.insert(resolved, Some(added));
            }
            Section::Update { hunks, move_to, .. } => {
                let (name, out) = match move_to {
                    Some(dest) => match resolve_for_write(root, dest) {
                        Ok(p) => match protected(policy.as_ref(), root, dest, &p) {
                            Some(reason) => return ToolOutcome::Denied(reason),
                            None => (dest, p),
                        },
                        Err(reason) => return ToolOutcome::Denied(reason),
                    },
                    None => (rel, resolved.clone()),
                };
                let mut text = match pending.get(&resolved) {
                    Some(Some(text)) => text.clone(),
                    Some(None) => {
                        return ToolOutcome::Denied(format!(
                            "cannot read `{rel}`: an earlier section removed it"
                        ));
                    }
                    None => match std::fs::read_to_string(&resolved) {
                        Ok(c) => Text::read(&c),
                        Err(e) => return ToolOutcome::Denied(format!("cannot read `{rel}`: {e}")),
                    },
                };
                for hunk in hunks {
                    match apply_hunk(&text.lines, hunk) {
                        Some(next) => text.lines = next,
                        None => {
                            return ToolOutcome::Denied(format!(
                                "hunk context not found in `{rel}`"
                            ));
                        }
                    }
                }
                // A rename onto the same file in another letter case
                // (`readme.md` to `README.md` on a case-insensitive disk)
                // resolves to the source, so it is renamed in place.
                // Judged on the paths as written: a link elsewhere that
                // resolves to the source is not a case-only rename.
                let same_folder = match (root.join(name).parent(), root.join(rel).parent()) {
                    (Some(a), Some(b)) => same_file(a, b),
                    _ => false,
                };
                if out != resolved {
                    if overwrites(&pending, &fresh, &out) {
                        replaced.push(name.clone());
                    }
                    // The moved content is new only if its source was.
                    if fresh.remove(&resolved) {
                        fresh.insert(out.clone());
                    } else {
                        fresh.remove(&out);
                    }
                    pending.insert(resolved.clone(), None);
                }
                let written = text.render();
                pending.insert(out.clone(), Some(text));
                let text = written;
                steps.push(if out == resolved && name != rel && same_folder {
                    let renamed = resolved
                        .with_file_name(Path::new(name.as_str()).file_name().unwrap_or_default());
                    Step::Rename {
                        name: name.clone(),
                        from: resolved,
                        to: renamed,
                        text,
                    }
                } else {
                    Step::Move {
                        name: name.clone(),
                        out,
                        from: resolved,
                        text,
                    }
                });
            }
            Section::Delete { .. } => {
                let held = match pending.get(&resolved) {
                    Some(Some(text)) => text.lines.len(),
                    Some(None) => {
                        return ToolOutcome::Denied(format!(
                            "cannot delete `{rel}`: an earlier section removed it"
                        ));
                    }
                    None if resolved.is_file() => count_lines(&resolved),
                    None => {
                        return ToolOutcome::Denied(format!("cannot delete `{rel}`: not a file"));
                    }
                };
                pending.insert(resolved.clone(), None);
                fresh.remove(&resolved);
                deleted.push(json!({"path": rel, "lines": held}));
                steps.push(Step::Delete {
                    name: rel.clone(),
                    path: resolved,
                });
            }
        }
    }

    // Only a disk error can stop a write now; the reason then names every
    // path already written, so the model knows what changed.
    let mut applied: Vec<String> = Vec::new();
    for step in steps {
        let (name, done) = match step {
            Step::Write { name, out, text } => {
                let done =
                    write_new(&out, &text).map_err(|e| format!("cannot write `{name}`: {e}"));
                (name, done)
            }
            // The new text is written under the source name first, so a
            // failed write leaves the file as it was, name and all.
            Step::Rename {
                name,
                from,
                to,
                text,
            } => {
                let done = std::fs::write(&from, text)
                    .and_then(|()| std::fs::rename(&from, &to))
                    .map_err(|e| format!("cannot rename to `{name}`: {e}"));
                (name, done)
            }
            // The new file is written whole before the old one goes, so a
            // failure leaves the original in place.
            Step::Move {
                name,
                out,
                from,
                text,
            } => {
                let done = write_new(&out, &text)
                    .map_err(|e| format!("cannot write `{name}`: {e}"))
                    .and_then(|()| {
                        if out != from && from.exists() && !same_file(&out, &from) {
                            std::fs::remove_file(&from).map_err(|e| {
                                format!("wrote `{name}` but cannot remove its source: {e}")
                            })
                        } else {
                            Ok(())
                        }
                    });
                (name, done)
            }
            Step::Delete { name, path } => {
                let done =
                    std::fs::remove_file(&path).map_err(|e| format!("cannot delete `{name}`: {e}"));
                (name, done)
            }
        };
        if let Err(reason) = done {
            return ToolOutcome::Denied(if applied.is_empty() {
                reason
            } else {
                format!("{reason}; already applied: {}", applied.join(", "))
            });
        }
        applied.push(name);
    }

    ToolOutcome::Ok(json!({"applied": applied, "deleted": deleted, "replaced": replaced}))
}

/// How a file writes its lines: the line ending it uses most (a tie
/// going to its first line's), whether its last line ends in one, and
/// whether it opens with a UTF-8 byte order mark. Hunks are applied on the
/// lines with all three taken off, and the file is written back with them,
/// so a CRLF file stays CRLF byte for byte outside the hunk, as Codex's
/// `apply-patch/src/text_file.rs` keeps it (where Codex keeps each line's
/// own ending, a mixed file here takes its majority ending throughout).
#[derive(Clone, Copy)]
struct Form {
    crlf: bool,
    trailing: bool,
    bom: bool,
}

impl Form {
    /// A new file's form: the patch's own ending (CRLF when its first line
    /// ends in one), no last line ending and no mark, as an Add always
    /// wrote it.
    fn of_patch(patch: &str) -> Form {
        Form {
            crlf: patch
                .find('\n')
                .is_some_and(|at| patch[..at].ends_with('\r')),
            trailing: false,
            bom: false,
        }
    }
}

/// A file's lines and the [`Form`] they are written back in.
#[derive(Clone)]
struct Text {
    lines: Vec<String>,
    form: Form,
}

impl Text {
    fn read(content: &str) -> Text {
        let body = content.strip_prefix('\u{feff}');
        let bom = body.is_some();
        let body = body.unwrap_or(content);
        let crlf_count = body.matches("\r\n").count();
        let lf_count = body.matches('\n').count() - crlf_count;
        let first_crlf = body.find('\n').is_some_and(|at| body[..at].ends_with('\r'));
        Text {
            lines: body.lines().map(str::to_string).collect(),
            form: Form {
                crlf: crlf_count > lf_count || (crlf_count == lf_count && first_crlf),
                trailing: body.ends_with('\n'),
                bom,
            },
        }
    }

    fn render(&self) -> String {
        let ending = if self.form.crlf { "\r\n" } else { "\n" };
        let mut out = String::from(if self.form.bom { "\u{feff}" } else { "" });
        out.push_str(&self.lines.join(ending));
        if self.form.trailing && !self.lines.is_empty() {
            out.push_str(ending);
        }
        out
    }
}

/// One write the checked patch makes, in patch order.
enum Step {
    Write {
        name: String,
        out: PathBuf,
        text: String,
    },
    /// A case-only rename: the source rewritten, then renamed in place.
    Rename {
        name: String,
        from: PathBuf,
        to: PathBuf,
        text: String,
    },
    /// An update, `out` its Move to destination or the source itself.
    Move {
        name: String,
        out: PathBuf,
        from: PathBuf,
        text: String,
    },
    Delete {
        name: String,
        path: PathBuf,
    },
}

/// Writes `text` to `out`, creating its folders first.
fn write_new(out: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(out, text)
}

/// Each file a patch writes as the Claude Code call that would write it, for
/// a workspace's hooks (`conventions::permissions::claude_tool_inputs`):
/// `(tool, path, input)`, `input` still without its `file_path`. An Add is
/// a `Write` with its `content`; an Update an `Edit` whose `old_string` and
/// `new_string` are its hunks' before and after text, and a `*** Move to:`
/// destination gets the same `Edit` under its own path; a Delete an `Edit`
/// with both strings empty. `None` when the patch does not parse, which
/// the tool refuses anyway.
pub(crate) fn claude_writes(patch: &str) -> Option<Vec<(&'static str, String, Value)>> {
    let joined = |hunks: &[Hunk], side: fn(&Hunk) -> &Vec<String>| {
        hunks
            .iter()
            .map(|h| side(h).join("\n"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut writes = Vec::new();
    for section in parse(patch).ok()? {
        match section {
            Section::Add { path, lines } => {
                writes.push(("Write", path, json!({"content": lines.join("\n")})));
            }
            Section::Update {
                path,
                move_to,
                hunks,
            } => {
                let edit = json!({
                    "old_string": joined(&hunks, |h| &h.before),
                    "new_string": joined(&hunks, |h| &h.after),
                });
                writes.push(("Edit", path, edit.clone()));
                if let Some(dest) = move_to {
                    writes.push(("Edit", dest, edit));
                }
            }
            Section::Delete { path } => {
                writes.push(("Edit", path, json!({"old_string": "", "new_string": ""})));
            }
        }
    }
    Some(writes)
}

/// A file's line count as `str::lines` counts it, read in chunks so a
/// multi-GB file is never held whole; 0 when it cannot be read.
fn count_lines(path: &Path) -> usize {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return 0;
    };
    let mut buf = [0u8; 64 * 1024];
    let (mut newlines, mut last) = (0, b'\n');
    loop {
        match file.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                newlines += buf[..n].iter().filter(|&&b| b == b'\n').count();
                last = buf[n - 1];
            }
        }
    }
    // A last line with no line feed still counts.
    newlines + usize::from(last != b'\n')
}

/// Whether two existing paths name one file (a case-only rename leaves the
/// source path still opening the renamed file on a case-insensitive disk).
fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Why `rel` (resolved to `real`) may not be written under `policy`: it
/// lies in a protected folder by its own name or where it really leads.
fn protected(policy: Option<&Policy>, root: &Path, rel: &str, real: &Path) -> Option<String> {
    let policy = policy?;
    let root_canon = root.canonicalize().ok()?;
    let mut lexical = root_canon.clone();
    for comp in Path::new(rel).components() {
        match comp {
            std::path::Component::ParentDir => {
                lexical.pop();
            }
            std::path::Component::Normal(part) => lexical.push(part),
            _ => {}
        }
    }
    let folder = policy
        .protected_folder(&root_canon, &lexical)
        .or_else(|| policy.protected_folder(&root_canon, real))?;
    Some(format!(
        "`{rel}` is in the protected folder {folder}: {}. Only an `unconfined` escalation the user allows writes it.",
        sandbox::blocked(Mode::WorkspaceWrite)
    ))
}

/// Like `resolve`, but a file being added does not exist yet, so the escape
/// check runs on the lexical path rather than requiring it to exist first,
/// and `.git` is refused outright. A new path is checked again once its
/// deepest existing folder is canonicalized, so a link, a short name
/// (`GIT~1`) or another letter case (`.GIT` on NTFS) that lands inside
/// `.git` or outside the root is refused too, and so is a dangling link on
/// the way, which a write would follow out of the root.
fn resolve_for_write(root: &Path, rel: &str) -> Result<std::path::PathBuf, String> {
    let root_canon = root
        .canonicalize()
        .map_err(|e| format!("cannot resolve root: {e}"))?;
    if root_canon.join(rel).exists() {
        let resolved = resolve(root, rel)?;
        if is_inside_dot_git(&root_canon, &resolved) {
            return Err(format!("`{rel}` is inside .git, refused"));
        }
        return Ok(resolved);
    }
    // Not there yet (an Add File target): resolve lexically the same way
    // `resolve` does, but skip the existence-based symlink check.
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return Err(format!("`{rel}` is an absolute path, refused"));
    }
    let mut candidate = root_canon.clone();
    for comp in rel_path.components() {
        match comp {
            std::path::Component::ParentDir => {
                candidate.pop();
            }
            std::path::Component::CurDir => {}
            std::path::Component::Normal(part) => candidate.push(part),
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Err(format!("`{rel}` is an absolute path, refused"));
            }
        }
    }
    if !candidate.starts_with(&root_canon) {
        return Err(format!("`{rel}` escapes the root"));
    }
    if is_inside_dot_git(&root_canon, &candidate) {
        return Err(format!("`{rel}` is inside .git, refused"));
    }
    let existing = candidate
        .ancestors()
        .find(|a| a.exists())
        .unwrap_or(&root_canon);
    let real = existing
        .canonicalize()
        .map_err(|e| format!("cannot resolve `{rel}`: {e}"))?
        .join(candidate.strip_prefix(existing).unwrap_or(Path::new("")));
    if !real.starts_with(&root_canon) {
        return Err(format!("`{rel}` escapes the root"));
    }
    if is_inside_dot_git(&root_canon, &real) {
        return Err(format!("`{rel}` is inside .git, refused"));
    }
    // `exists()` is false for a dangling link, so the walk above stopped
    // below it; a write would follow it wherever it points.
    let mut below = existing.canonicalize().unwrap_or_default();
    for part in candidate
        .strip_prefix(existing)
        .unwrap_or(Path::new(""))
        .components()
    {
        below.push(part);
        if below
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            return Err(format!("`{rel}` is a link that does not resolve, refused"));
        }
    }
    Ok(real)
}

fn apply_hunk(lines: &[String], hunk: &Hunk) -> Option<Vec<String>> {
    if hunk.before.is_empty() {
        // A pure insertion with no anchor: append at the end.
        let mut out = lines.to_vec();
        out.extend(hunk.after.clone());
        return Some(out);
    }
    let window = hunk.before.len();
    if window > lines.len() {
        return None;
    }
    for start in 0..=(lines.len() - window) {
        if lines[start..start + window] == hunk.before[..] {
            let mut out = Vec::with_capacity(lines.len() - window + hunk.after.len());
            out.extend_from_slice(&lines[..start]);
            out.extend(hunk.after.clone());
            out.extend_from_slice(&lines[start + window..]);
            return Some(out);
        }
    }
    None
}

fn parse(patch: &str) -> Result<Vec<Section>, String> {
    let raw_lines: Vec<&str> = patch.lines().collect();
    let mut i = 0;
    while i < raw_lines.len() && raw_lines[i].trim().is_empty() {
        i += 1;
    }
    if i >= raw_lines.len() || raw_lines[i].trim() != "*** Begin Patch" {
        return Err("missing `*** Begin Patch`".into());
    }
    i += 1;

    let mut sections = Vec::new();
    while i < raw_lines.len() {
        let line = raw_lines[i];
        if line.trim() == "*** End Patch" {
            return Ok(sections);
        }
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            i += 1;
            let mut content = Vec::new();
            while i < raw_lines.len() && !raw_lines[i].starts_with("*** ") {
                content.push(
                    raw_lines[i]
                        .strip_prefix('+')
                        .unwrap_or(raw_lines[i])
                        .to_string(),
                );
                i += 1;
            }
            sections.push(Section::Add {
                path: path.trim().to_string(),
                lines: content,
            });
        } else if let Some(path) = line.strip_prefix("*** Update File: ") {
            i += 1;
            let move_to = raw_lines
                .get(i)
                .and_then(|l| l.strip_prefix("*** Move to: "))
                .map(|dest| dest.trim().to_string());
            if move_to.is_some() {
                i += 1;
            }
            let mut hunks = Vec::new();
            let mut before = Vec::new();
            let mut after = Vec::new();
            while i < raw_lines.len() && !raw_lines[i].starts_with("*** ") {
                let l = raw_lines[i];
                if l.starts_with("@@") {
                    if !before.is_empty() || !after.is_empty() {
                        hunks.push(Hunk { before, after });
                        before = Vec::new();
                        after = Vec::new();
                    }
                } else if let Some(rest) = l.strip_prefix(' ') {
                    before.push(rest.to_string());
                    after.push(rest.to_string());
                } else if let Some(rest) = l.strip_prefix('-') {
                    before.push(rest.to_string());
                } else if let Some(rest) = l.strip_prefix('+') {
                    after.push(rest.to_string());
                } else if !l.is_empty() {
                    return Err(format!("unrecognised patch line: `{l}`"));
                }
                i += 1;
            }
            if !before.is_empty() || !after.is_empty() {
                hunks.push(Hunk { before, after });
            }
            sections.push(Section::Update {
                path: path.trim().to_string(),
                move_to,
                hunks,
            });
        } else if let Some(path) = line.strip_prefix("*** Delete File: ") {
            i += 1;
            sections.push(Section::Delete {
                path: path.trim().to_string(),
            });
        } else if line.trim().is_empty() {
            i += 1;
        } else {
            return Err(format!("unrecognised patch line: `{line}`"));
        }
    }
    Err("missing `*** End Patch`".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_later_section_that_fails_leaves_no_earlier_write() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}").unwrap();
        std::fs::write(dir.path().join("gone.txt"), "bye").unwrap();
        let patch = [
            "*** Begin Patch",
            "*** Add File: notes.txt",
            "+hello",
            "*** Delete File: gone.txt",
            "*** Update File: a.rs",
            "-fn stale() {}",
            "+fn b() {}",
            "*** End Patch",
        ]
        .join("\n");
        let out = call(dir.path(), &json!({"patch": patch}));
        assert!(
            matches!(&out, ToolOutcome::Denied(r) if r.contains("a.rs")),
            "{out:?}"
        );
        assert!(!dir.path().join("notes.txt").exists());
        assert!(dir.path().join("gone.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.rs")).unwrap(),
            "fn a() {}"
        );
    }

    #[test]
    fn two_sections_on_one_file_chain() {
        let dir = tempfile::tempdir().unwrap();
        let patch = [
            "*** Begin Patch",
            "*** Add File: a.txt",
            "+one",
            "*** Update File: a.txt",
            "-one",
            "+two",
            "*** End Patch",
        ]
        .join("\n");
        let out = call(dir.path(), &json!({"patch": patch}));
        assert!(matches!(out, ToolOutcome::Ok(_)), "{out:?}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "two"
        );
    }

    #[test]
    fn deleting_a_missing_file_touches_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let patch =
            "*** Begin Patch\n*** Add File: n.txt\n+x\n*** Delete File: none.txt\n*** End Patch";
        let out = call(dir.path(), &json!({"patch": patch}));
        assert!(matches!(out, ToolOutcome::Denied(_)), "{out:?}");
        assert!(!dir.path().join("n.txt").exists());
    }

    #[test]
    fn adds_updates_and_deletes_a_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("keep.txt"), "one\ntwo\nthree").unwrap();
        std::fs::write(dir.path().join("gone.txt"), "bye").unwrap();

        let patch = [
            "*** Begin Patch",
            "*** Add File: new.txt",
            "+hello",
            "+world",
            "*** Update File: keep.txt",
            "@@",
            " one",
            "-two",
            "+TWO",
            " three",
            "*** Delete File: gone.txt",
            "*** End Patch",
        ]
        .join("\n");

        let out = call(dir.path(), &json!({"patch": patch}));
        match out {
            ToolOutcome::Ok(v) => {
                let applied: Vec<String> = v["applied"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|s| s.as_str().unwrap().to_string())
                    .collect();
                assert_eq!(applied, vec!["new.txt", "keep.txt", "gone.txt"]);
            }
            other => panic!("expected Ok, got {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join("new.txt")).unwrap(),
            "hello\nworld"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("keep.txt")).unwrap(),
            "one\nTWO\nthree"
        );
        assert!(!dir.path().join("gone.txt").exists());
    }

    fn patched(file: &str, body: &str, patch: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(file), body).unwrap();
        let out = call(dir.path(), &json!({"patch": patch}));
        assert!(matches!(out, ToolOutcome::Ok(_)), "{out:?}");
        String::from_utf8(std::fs::read(dir.path().join(file)).unwrap()).unwrap()
    }

    const TWO: &str =
        "*** Begin Patch\n*** Update File: f.txt\n@@\n one\n-two\n+TWO\n*** End Patch";

    #[test]
    fn a_crlf_file_patched_stays_crlf_byte_for_byte_outside_the_hunk() {
        assert_eq!(
            patched("f.txt", "zero\r\none\r\ntwo\r\nthree\r\n", TWO),
            "zero\r\none\r\nTWO\r\nthree\r\n"
        );
        // The patch's own ending does not matter for a file already there.
        assert_eq!(
            patched("f.txt", "one\r\ntwo\r\n", &TWO.replace('\n', "\r\n")),
            "one\r\nTWO\r\n"
        );
        assert_eq!(
            patched("f.txt", "one\ntwo\n", &TWO.replace('\n', "\r\n")),
            "one\nTWO\n"
        );
    }

    #[test]
    fn a_mixed_file_keeps_its_majority_ending() {
        // The first line ends in LF, but CRLF holds the majority.
        assert_eq!(
            patched("f.txt", "one\ntwo\r\nthree\r\nfour\r\n", TWO),
            "one\r\nTWO\r\nthree\r\nfour\r\n"
        );
        assert_eq!(
            patched("f.txt", "one\r\ntwo\nthree\nfour\n", TWO),
            "one\nTWO\nthree\nfour\n"
        );
        // A tie goes to the first line's ending.
        assert_eq!(patched("f.txt", "one\r\ntwo\n", TWO), "one\r\nTWO\r\n");
    }

    #[test]
    fn a_new_file_takes_the_patch_ending() {
        let dir = tempfile::tempdir().unwrap();
        let add = "*** Begin Patch\n*** Add File: a.txt\n+hello\n+world\n*** End Patch";
        assert!(matches!(
            call(dir.path(), &json!({"patch": add.replace('\n', "\r\n")})),
            ToolOutcome::Ok(_)
        ));
        assert_eq!(
            std::fs::read(dir.path().join("a.txt")).unwrap(),
            b"hello\r\nworld"
        );
        let add = add.replace("a.txt", "b.txt");
        assert!(matches!(
            call(dir.path(), &json!({"patch": add})),
            ToolOutcome::Ok(_)
        ));
        assert_eq!(
            std::fs::read(dir.path().join("b.txt")).unwrap(),
            b"hello\nworld"
        );
    }

    #[test]
    fn a_trailing_newline_is_kept_as_found() {
        assert_eq!(patched("f.txt", "one\ntwo", TWO), "one\nTWO");
        assert_eq!(patched("f.txt", "one\ntwo\n", TWO), "one\nTWO\n");
        assert_eq!(patched("f.txt", "one\r\ntwo", TWO), "one\r\nTWO");
        let all = "*** Begin Patch\n*** Update File: f.txt\n@@\n-one\n-two\n*** End Patch";
        assert_eq!(patched("f.txt", "one\ntwo\n", all), "");
    }

    #[test]
    fn a_byte_order_mark_is_kept() {
        let first = "*** Begin Patch\n*** Update File: f.txt\n@@\n-one\n+ONE\n*** End Patch";
        assert_eq!(
            patched("f.txt", "\u{feff}one\r\ntwo\r\n", first),
            "\u{feff}ONE\r\ntwo\r\n"
        );
        let moved = "*** Begin Patch\n*** Update File: f.txt\n*** Move to: g.txt\n@@\n-one\n+ONE\n*** End Patch";
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "\u{feff}one\r\n").unwrap();
        assert!(matches!(
            call(dir.path(), &json!({"patch": moved})),
            ToolOutcome::Ok(_)
        ));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("g.txt")).unwrap(),
            "\u{feff}ONE\r\n"
        );
    }

    #[test]
    fn a_path_outside_the_root_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let patch = "*** Begin Patch\n*** Add File: ../escape.txt\n+x\n*** End Patch";
        let out = call(dir.path(), &json!({"patch": patch}));
        assert!(matches!(out, ToolOutcome::Denied(_)));
        assert!(!dir.path().parent().unwrap().join("escape.txt").exists());
    }

    #[test]
    fn a_move_with_no_hunk_renames_the_file_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("old.txt"), "same").unwrap();
        let patch =
            "*** Begin Patch\n*** Update File: old.txt\n*** Move to: new.txt\n*** End Patch";
        let out = call(dir.path(), &json!({"patch": patch}));
        match out {
            ToolOutcome::Ok(v) => assert_eq!(v["applied"], json!(["new.txt"])),
            other => panic!("expected Ok, got {other:?}"),
        }
        assert!(!dir.path().join("old.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("new.txt")).unwrap(),
            "same"
        );
    }

    #[test]
    fn a_move_into_dot_git_is_refused_and_touches_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join("old.txt"), "same").unwrap();
        let patch = "*** Begin Patch\n*** Update File: old.txt\n*** Move to: .git/hooks/evil\n*** End Patch";
        let out = call(dir.path(), &json!({"patch": patch}));
        assert!(matches!(out, ToolOutcome::Denied(_)), "{out:?}");
        assert!(dir.path().join("old.txt").exists());
        assert!(!dir.path().join(".git/hooks/evil").exists());
    }

    #[test]
    fn a_path_into_dot_git_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let patch = "*** Begin Patch\n*** Add File: .git/hooks/evil\n+x\n*** End Patch";
        let out = call(dir.path(), &json!({"patch": patch}));
        assert!(matches!(out, ToolOutcome::Denied(_)));
    }

    #[test]
    fn a_deleted_file_reports_the_lines_it_held() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "1\n2\n3").unwrap();
        std::fs::write(dir.path().join("b.txt"), "1\n2\n").unwrap();
        std::fs::write(dir.path().join("c.txt"), "").unwrap();
        let patch = "*** Begin Patch\n*** Delete File: a.txt\n*** Delete File: b.txt\n*** Delete File: c.txt\n*** End Patch";
        match call(dir.path(), &json!({"patch": patch})) {
            ToolOutcome::Ok(v) => assert_eq!(
                v["deleted"],
                json!([
                    {"path": "a.txt", "lines": 3},
                    {"path": "b.txt", "lines": 2},
                    {"path": "c.txt", "lines": 0}
                ])
            ),
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn an_add_over_an_existing_file_is_reported_as_replaced() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("README.md"),
            "mine
",
        )
        .unwrap();
        let patch = "*** Begin Patch
*** Add File: README.md
+new
*** Add File: n.txt
+n
*** Add File: n.txt
+again
*** End Patch";
        match call(dir.path(), &json!({"patch": patch})) {
            ToolOutcome::Ok(v) => assert_eq!(v["replaced"], json!(["README.md"])),
            other => panic!("expected Ok, got {other:?}"),
        }
        // A later call adding it again replaced it too, and deleting it
        // then removes the file the turn did not create.
        let again = "*** Begin Patch
*** Add File: README.md
+x
*** Delete File: README.md
*** End Patch";
        match call(dir.path(), &json!({"patch": again})) {
            ToolOutcome::Ok(v) => assert_eq!(v["replaced"], json!(["README.md"])),
            other => panic!("expected Ok, got {other:?}"),
        }
        assert!(!dir.path().join("README.md").exists());
    }

    /// A Move to onto a file already there loses that file, so it is
    /// listed; one onto a file an earlier Add of the patch created, or
    /// onto nothing, is not, and an Add over a moved-in new file is not.
    #[test]
    fn a_move_onto_an_existing_file_is_reported_as_replaced() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "x\n").unwrap();
        std::fs::write(dir.path().join("b.rs"), "b\n").unwrap();
        std::fs::write(dir.path().join("c.rs"), "c\n").unwrap();
        let patch = "*** Begin Patch\n*** Update File: a.rs\n*** Move to: b.rs\n@@\n-x\n+y\n*** Add File: n.rs\n+n\n*** Update File: c.rs\n*** Move to: n.rs\n@@\n c\n*** Add File: m.rs\n+m\n*** Update File: m.rs\n*** Move to: k.rs\n@@\n m\n*** Add File: k.rs\n+k\n*** End Patch";
        match call(dir.path(), &json!({"patch": patch})) {
            ToolOutcome::Ok(v) => assert_eq!(v["replaced"], json!(["b.rs"])),
            other => panic!("expected Ok, got {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.rs"))
                .unwrap()
                .trim(),
            "y"
        );
        assert!(!dir.path().join("a.rs").exists());
    }

    /// A dangling link inside the root would carry a write wherever it
    /// points, so it is refused as an Add target and as a Move to
    /// destination, and nothing is written outside.
    #[cfg(unix)]
    #[test]
    fn a_dangling_link_is_refused_as_a_write_target() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("old.txt"), "a").unwrap();
        std::os::unix::fs::symlink("../outside.txt", root.join("link.txt")).unwrap();
        std::os::unix::fs::symlink("../outdir", root.join("dirlink")).unwrap();
        for patch in [
            "*** Begin Patch\n*** Update File: old.txt\n*** Move to: link.txt\n@@\n-a\n+payload\n*** End Patch",
            "*** Begin Patch\n*** Add File: link.txt\n+payload\n*** End Patch",
            "*** Begin Patch\n*** Add File: dirlink/x.txt\n+payload\n*** End Patch",
        ] {
            let out = call(&root, &json!({"patch": patch}));
            assert!(matches!(out, ToolOutcome::Denied(_)), "{patch}: {out:?}");
        }
        assert!(!parent.path().join("outside.txt").exists());
        assert!(!parent.path().join("outdir").exists());
        assert!(root.join("old.txt").exists());
    }

    /// A Move to onto a link naming the source keeps its own folder: the
    /// case-only rename shortcut applies only inside one folder.
    #[cfg(unix)]
    #[test]
    fn a_move_onto_a_link_to_its_source_leaves_nothing_dangling() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("a")).unwrap();
        std::fs::create_dir(dir.path().join("b")).unwrap();
        std::fs::write(dir.path().join("a/real.txt"), "x").unwrap();
        std::os::unix::fs::symlink("../a/real.txt", dir.path().join("b/link.txt")).unwrap();
        let patch =
            "*** Begin Patch\n*** Update File: a/real.txt\n*** Move to: b/link.txt\n*** End Patch";
        let out = call(dir.path(), &json!({"patch": patch}));
        assert!(matches!(out, ToolOutcome::Ok(_)), "{out:?}");
        assert!(!dir.path().join("a/link.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b/link.txt")).unwrap(),
            "x"
        );
    }
}

#[cfg(test)]
mod sandboxed {
    use super::*;

    fn policy(mode: Mode, root: &Path) -> Policy {
        Policy {
            mode,
            root: root.to_path_buf(),
            temp: root.join("tmp"),
            deny_read: Vec::new(),
            hidden: Vec::new(),
            omnix_home: None,
        }
    }

    fn patch(path: &str) -> Value {
        json!({"patch": format!("*** Begin Patch\n*** Add File: {path}\n+x\n*** End Patch")})
    }

    fn escalate(mut args: Value, mode: &str) -> Value {
        args["sandbox"] = json!(mode);
        args["justification"] = json!("the user asked for it");
        args
    }

    #[test]
    fn read_only_refuses_every_patch_with_the_sandbox_words() {
        let dir = tempfile::tempdir().unwrap();
        let p = policy(Mode::ReadOnly, dir.path());
        match call_with(dir.path(), &patch("a.txt"), Some(&p)) {
            ToolOutcome::Denied(r) => {
                assert!(r.starts_with("Blocked by the sandbox (read-only)"), "{r}")
            }
            other => panic!("{other:?}"),
        }
        assert!(!dir.path().join("a.txt").exists());
        let escalated = escalate(patch("a.txt"), "workspace-write");
        assert!(matches!(
            call_with(dir.path(), &escalated, Some(&p)),
            ToolOutcome::Ok(_)
        ));
        assert!(dir.path().join("a.txt").is_file());
    }

    #[test]
    fn a_protected_folder_is_refused_existing_or_not_and_unconfined_lifts_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".codex")).unwrap();
        let p = policy(Mode::WorkspaceWrite, dir.path());
        for path in [
            ".claude/settings.json",
            ".codex/config.toml",
            ".AWS/credentials",
            ".omnix/x",
            "src/../.agents/a.md",
        ] {
            match call_with(dir.path(), &patch(path), Some(&p)) {
                ToolOutcome::Denied(r) => {
                    assert!(
                        r.contains("Blocked by the sandbox (workspace-write)"),
                        "{r}"
                    )
                }
                other => panic!("{path}: {other:?}"),
            }
        }
        assert!(matches!(
            call_with(dir.path(), &patch("src/ok.rs"), Some(&p)),
            ToolOutcome::Ok(_)
        ));
        let lifted = escalate(patch(".claude/settings.json"), "unconfined");
        assert!(matches!(
            call_with(dir.path(), &lifted, Some(&p)),
            ToolOutcome::Ok(_)
        ));
        let git = escalate(patch(".git/hooks/pre-commit"), "unconfined");
        assert!(
            matches!(
                call_with(dir.path(), &git, Some(&p)),
                ToolOutcome::Denied(_)
            ),
            ".git stays refused in every mode"
        );
    }

    #[test]
    fn a_move_into_a_protected_folder_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x\n").unwrap();
        let p = policy(Mode::WorkspaceWrite, dir.path());
        let args = json!({"patch": "*** Begin Patch\n*** Update File: a.txt\n*** Move to: .agents/a.txt\n*** End Patch"});
        assert!(matches!(
            call_with(dir.path(), &args, Some(&p)),
            ToolOutcome::Denied(_)
        ));
        assert!(dir.path().join("a.txt").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_into_a_protected_folder_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".claude")).unwrap();
        std::os::unix::fs::symlink(dir.path().join(".claude"), dir.path().join("cfg")).unwrap();
        let p = policy(Mode::WorkspaceWrite, dir.path());
        assert!(matches!(
            call_with(dir.path(), &patch("cfg/settings.json"), Some(&p)),
            ToolOutcome::Denied(_)
        ));
        assert!(!dir.path().join(".claude").join("settings.json").exists());
    }
}

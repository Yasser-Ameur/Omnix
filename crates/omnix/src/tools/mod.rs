//! `LocalTools`, the one `ToolHandler` this crate ships (`docs/omnix.md`
//! 4.5): three read-only tools, always parallel safe, plus `apply_patch` and
//! `run_command`, which never are. `run_command` only exists when the caller
//! constructs `LocalTools` with `allow_command = true`; the loop in `run.rs`
//! never knows the difference between "denied" and "was never offered",
//! which is the point.
//!
//! `browser` and `computer` (`docs/omnix.md` 4.16) are separate, opt-in
//! `ToolHandler`s (`browser::BrowserTools`, `computer::ComputerTools`),
//! never folded into `LocalTools`: a caller that wants either offers
//! `brain::Combined::new(local_tools, that_tools)` the same way
//! `apps/omnix/src/turn.rs` layers `BrainTools` and `SkillTools` on,
//! and leaves it out of the combination entirely when it is disabled
//! (`[browser] enabled = false`, `ComputerTools::maybe_new` returning `None`
//! for `[computer] enabled = false`).

pub mod apply_patch;
pub mod brain;
pub mod browser;
pub mod computer;
pub mod grep_files;
pub mod list_dir;
pub mod monitor;
pub mod read_file;
pub mod run_command;
pub mod sandbox;
pub mod spawn;

use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

use crate::model::{ToolHandler, ToolOutcome, ToolSpec};

/// Resolves a caller-given relative path under `root`, refusing an absolute
/// path, a `..` that walks out of `root`, and (once the path exists) a
/// symlink that resolves outside `root`.
pub(crate) fn resolve(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return Err(format!("`{rel}` is an absolute path, refused"));
    }
    let root = root
        .canonicalize()
        .map_err(|e| format!("cannot resolve root: {e}"))?;
    let mut candidate = root.clone();
    for comp in rel_path.components() {
        match comp {
            Component::ParentDir => {
                candidate.pop();
            }
            Component::CurDir => {}
            Component::Normal(part) => candidate.push(part),
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("`{rel}` is an absolute path, refused"));
            }
        }
    }
    if !candidate.starts_with(&root) {
        return Err(format!("`{rel}` escapes the root"));
    }
    if candidate.exists() {
        let real = candidate
            .canonicalize()
            .map_err(|e| format!("cannot resolve `{rel}`: {e}"))?;
        if !real.starts_with(&root) {
            return Err(format!("`{rel}` escapes the root through a symlink"));
        }
        return Ok(real);
    }
    Ok(candidate)
}

/// The root and path a reader (`read_file`, `list_dir`, `grep_files`) runs
/// on: an absolute `rel` under the
/// running call's own spill folder (`model::call_extras`'s run folder
/// joined with `spill::DIR`), checked where it really leads, reads there,
/// that folder its root, so the model can open the file a cut result's
/// banner named; anything else is `root` and `rel` as given, for
/// [`resolve`] to judge. A call the loop did not start (a decided call, the
/// MCP bridge) has no spill folder and reads only under `root`.
pub(crate) fn reader_root(root: &Path, rel: &str) -> (PathBuf, String) {
    if Path::new(rel).is_absolute()
        && let Some(run_dir) = crate::model::call_extras().spill_dir
        && let Ok(folder) = run_dir.join(crate::spill::DIR).canonicalize()
        && let Ok(real) = Path::new(rel).canonicalize()
        && let Ok(inner) = real.strip_prefix(&folder)
    {
        let inner = inner.to_string_lossy();
        let inner = if inner.is_empty() {
            ".".to_string()
        } else {
            inner.into_owned()
        };
        return (folder, inner);
    }
    (root.to_path_buf(), rel.to_string())
}

/// Refuses a path inside `.git`: `apply_patch` never touches the repository
/// metadata, add, update or delete. Compared the way Windows opens a name,
/// in any letter case and with trailing dots and spaces dropped, so `.GIT`
/// and `.git.` are the same folder.
pub(crate) fn is_inside_dot_git(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root)
        .map(|rel| {
            rel.components().any(|c| {
                c.as_os_str().to_str().is_some_and(|name| {
                    name.trim_end_matches(['.', ' '])
                        .eq_ignore_ascii_case(".git")
                })
            })
        })
        .unwrap_or(false)
}

/// A call's `sandbox` escalation: one call under a wider
/// mode, always asked about.
static SANDBOX_FIELD: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    json!({
        "type": "string",
        "enum": ["workspace-write", "unconfined"],
        "description": "Only when the sandbox blocked this call: run it once under this wider mode. The user is always asked.",
    })
});

/// Why the escalation is needed, shown to the user who decides it.
static JUSTIFICATION_FIELD: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    json!({
        "type": "string",
        "description": "With `sandbox`: one sentence telling the user why this call needs the wider mode.",
    })
});

pub struct LocalTools {
    pub root: PathBuf,
    pub allow_command: bool,
    /// The Stop flag, item sink and session `run_command` runs under;
    /// the default is a bare call.
    pub command: run_command::Context,
}

impl LocalTools {
    pub fn new(root: impl Into<PathBuf>) -> LocalTools {
        LocalTools {
            root: root.into(),
            allow_command: false,
            command: run_command::Context::default(),
        }
    }

    fn spec(name: &str, description: &str, schema: Value, parallel_safe: bool) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: description.into(),
            schema,
            strict: false,
            parallel_safe,
        }
    }
}

impl ToolHandler for LocalTools {
    fn specs(&self) -> Vec<ToolSpec> {
        let mut specs = vec![
            LocalTools::spec(
                "read_file",
                "Reads a text file under the root, optionally a line range.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "offset": {"type": "integer"},
                        "limit": {"type": "integer"},
                    },
                    "required": ["path"],
                }),
                true,
            ),
            LocalTools::spec(
                "list_dir",
                "Lists a directory under the root, up to depth 3, hidden entries excluded.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "depth": {"type": "integer"},
                        "response_format": {"type": "string", "enum": ["concise", "detailed"]},
                    },
                }),
                true,
            ),
            LocalTools::spec(
                "grep_files",
                "Searches text files under the root for a pattern, fixed string or regex.",
                json!({
                    "type": "object",
                    "properties": {
                        "pattern": {"type": "string"},
                        "path": {"type": "string"},
                        "regex": {"type": "boolean"},
                        "max_lines": {"type": "integer"},
                        "response_format": {"type": "string", "enum": ["concise", "detailed"]},
                    },
                    "required": ["pattern"],
                }),
                true,
            ),
            LocalTools::spec(
                "apply_patch",
                apply_patch::DESCRIPTION,
                json!({
                    "type": "object",
                    "properties": {
                        "patch": {"type": "string"},
                        "sandbox": SANDBOX_FIELD.clone(),
                        "justification": JUSTIFICATION_FIELD.clone(),
                    },
                    "required": ["patch"],
                }),
                false,
            ),
        ];
        if self.allow_command {
            specs.push(LocalTools::spec(
                "run_command",
                "Runs a command under the root with no shell, subject to a hardline blocklist. \
                 Everything it starts is killed when it ends; `background: true` returns a \
                 `job_id` at once for a long lived process, `{job_id}` reads that job's output \
                 and `{job_id, stop: true}` ends it.",
                json!({
                    "type": "object",
                    "properties": {
                        "command": {"type": "array", "items": {"type": "string"}},
                        "timeout_secs": {"type": "integer"},
                        "background": {"type": "boolean"},
                        "job_id": {"type": "string"},
                        "stop": {"type": "boolean"},
                        "sandbox": SANDBOX_FIELD.clone(),
                        "justification": JUSTIFICATION_FIELD.clone(),
                    },
                }),
                false,
            ));
            // A command's lines as events, offered
            // where `run_command` is, under its permission path.
            specs.push(LocalTools::spec(
                monitor::NAME,
                monitor::DESCRIPTION,
                monitor::schema(),
                false,
            ));
        }
        specs
    }

    fn call(&self, name: &str, args: &Value) -> ToolOutcome {
        match name {
            "read_file" => read_file::call(&self.root, args),
            "list_dir" => list_dir::call(&self.root, args),
            "grep_files" => grep_files::call(&self.root, args),
            "apply_patch" => {
                apply_patch::call_with(&self.root, args, self.command.policy().as_ref())
            }
            "run_command" if self.allow_command => {
                run_command::call_with(&self.root, args, &self.command)
            }
            monitor::NAME if self.allow_command => monitor::call(&self.root, args, &self.command),
            other => ToolOutcome::Denied(format!("unknown tool `{other}`")),
        }
    }
}

/// The tools a route offers (`docs/omnix.md` 4.5): `full`, every tool the
/// stack holds, or `minimal`, `run_command` and `apply_patch` alone, the
/// DeepSeek harness's benchmarking mode, for measuring a model without the
/// harness's other tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Profile {
    #[default]
    Full,
    Minimal,
}

impl Profile {
    /// The tools `minimal` keeps.
    pub const MINIMAL: &'static [&'static str] = &["run_command", "apply_patch"];

    /// The profile a word names; `None` for any other word.
    pub fn parse(word: &str) -> Option<Profile> {
        match word {
            "full" => Some(Profile::Full),
            "minimal" => Some(Profile::Minimal),
            _ => None,
        }
    }

    fn keeps(self, name: &str) -> bool {
        self == Profile::Full || Profile::MINIMAL.contains(&name)
    }
}

/// A stack cut to a `Profile`: only the kept tools are offered, and a call
/// to any other is refused as unknown, never run.
pub struct Profiled<'a> {
    pub inner: &'a dyn ToolHandler,
    pub profile: Profile,
}

impl ToolHandler for Profiled<'_> {
    fn specs(&self) -> Vec<ToolSpec> {
        let mut specs = self.inner.specs();
        specs.retain(|s| self.profile.keeps(&s.name));
        specs
    }

    fn call(&self, name: &str, args: &Value) -> ToolOutcome {
        if self.profile.keeps(name) {
            self.inner.call(name, args)
        } else {
            ToolOutcome::Denied(format!("unknown tool `{name}`"))
        }
    }

    fn reminders(&self) -> Vec<String> {
        self.inner.reminders()
    }

    fn compacted(&self) -> Vec<String> {
        self.inner.compacted()
    }

    fn hooks(&self) -> Option<&crate::conventions::hooks::Runner> {
        self.inner.hooks()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_minimal_profile_offers_and_runs_only_run_command_and_apply_patch() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hi").unwrap();
        let mut local = LocalTools::new(dir.path());
        local.allow_command = true;
        let minimal = Profiled {
            inner: &local,
            profile: Profile::Minimal,
        };
        let mut names: Vec<String> = minimal.specs().into_iter().map(|s| s.name).collect();
        names.sort();
        assert_eq!(names, ["apply_patch", "run_command"]);
        assert!(matches!(
            minimal.call("read_file", &json!({"path": "a.txt"})),
            ToolOutcome::Denied(m) if m.contains("unknown tool")
        ));
        let full = Profiled {
            inner: &local,
            profile: Profile::Full,
        };
        assert_eq!(full.specs().len(), local.specs().len());
        assert!(matches!(
            full.call("read_file", &json!({"path": "a.txt"})),
            ToolOutcome::Ok(_)
        ));
        assert_eq!(Profile::parse("minimal"), Some(Profile::Minimal));
        assert_eq!(Profile::parse("full"), Some(Profile::Full));
        assert_eq!(Profile::parse("tiny"), None);
    }

    #[test]
    fn a_relative_path_resolves_under_the_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hi").unwrap();
        let resolved = resolve(dir.path(), "a.txt").unwrap();
        assert_eq!(resolved, dir.path().canonicalize().unwrap().join("a.txt"));
    }

    #[test]
    fn a_parent_dir_escape_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        assert!(resolve(&sub, "../../etc/passwd").is_err());
    }

    #[test]
    fn an_absolute_path_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let abs = if cfg!(windows) { "C:\\Windows" } else { "/etc" };
        assert!(resolve(dir.path(), abs).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_pointing_outside_the_root_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "s").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), dir.path().join("link")).unwrap();
        assert!(resolve(dir.path(), "link").is_err());
    }
}

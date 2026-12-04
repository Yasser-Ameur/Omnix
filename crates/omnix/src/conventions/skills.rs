//! `.claude/skills/<name>/SKILL.md`, nested skills, `~/.claude/skills`,
//! `.agents/skills` (Codex's layering) and legacy `.claude/commands/*.md`
//! (`docs/omnix.md` 4.15): discovered as data, rendered into a prompt on
//! demand, and offered as two tools once there are too many to list in
//! every system prompt.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::model::{ToolHandler, ToolOutcome, ToolSpec};

use super::find_git_root;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub disable_model_invocation: bool,
    pub user_invocable: bool,
    pub allowed_tools: Vec<String>,
    pub paths: Vec<String>,
    pub body_len: usize,
}

/// Every skill visible from `cwd`: managed and user skills, nested
/// `.claude/skills` from the git root down to `cwd`, `.agents/skills`, and
/// legacy `.claude/commands/*.md` files as skills with no `paths` or
/// `allowed-tools` (`docs/omnix.md` 4.15).
pub fn discover(cwd: &Path, home: &Path) -> Vec<Skill> {
    let git_root = find_git_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let mut skills = Vec::new();

    read_skills_dir(&home.join(".claude").join("skills"), &mut skills);

    for dir in ancestors(&git_root, cwd) {
        read_skills_dir(&dir.join(".claude").join("skills"), &mut skills);
    }
    read_skills_dir(&cwd.join(".agents").join("skills"), &mut skills);

    read_command_files(&cwd.join(".claude").join("commands"), &mut skills);

    skills
}

/// `root`, then each folder from it down to `cwd`; just `cwd` when it is
/// not under `root`.
pub(super) fn ancestors(root: &Path, cwd: &Path) -> Vec<PathBuf> {
    let Ok(rel) = cwd.strip_prefix(root) else {
        return vec![cwd.to_path_buf()];
    };
    let mut dirs = vec![root.to_path_buf()];
    let mut current = root.to_path_buf();
    for component in rel.components() {
        current = current.join(component);
        dirs.push(current.clone());
    }
    dirs
}

fn read_skills_dir(dir: &Path, out: &mut Vec<Skill>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut subdirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    subdirs.sort();
    for subdir in subdirs {
        let skill_md = subdir.join("SKILL.md");
        if let Some(skill) = load_skill(
            &skill_md,
            subdir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default(),
        ) {
            out.push(skill);
        }
    }
}

fn read_command_files(dir: &Path, out: &mut Vec<Skill>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("md"))
        .collect();
    files.sort();
    for file in files {
        let name = file
            .file_stem()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if let Some(skill) = load_skill(&file, name) {
            out.push(skill);
        }
    }
}

fn load_skill(path: &Path, default_name: &str) -> Option<Skill> {
    let raw = fs::read_to_string(path).ok()?;
    let (front, body) = super::parse_front_matter(&raw);
    let name = front
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| default_name.to_string());
    let description = front
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    Some(Skill {
        name,
        description,
        path: path.to_path_buf(),
        disable_model_invocation: front
            .get("disable-model-invocation")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        user_invocable: front
            .get("user-invocable")
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
        allowed_tools: front
            .get("allowed-tools")
            .map(|v| v.as_list())
            .unwrap_or_default(),
        paths: front.get("paths").map(|v| v.as_list()).unwrap_or_default(),
        body_len: body.len(),
    })
}

/// Environment for `$ARGUMENTS`, `$1`.. and `${CLAUDE_*}` substitution.
#[derive(Debug, Clone, Default)]
pub struct RenderEnv {
    pub project_dir: String,
    pub session_id: String,
}

/// Renders a skill's body with its arguments and environment substituted
/// (`docs/omnix.md` 4.15): `$ARGUMENTS` the whole joined list,
/// `$ARGUMENTS[N]` and `$N` one argument (1-indexed, matching `$1` in a
/// shell), `${CLAUDE_SKILL_DIR}`, `${CLAUDE_PROJECT_DIR}`,
/// `${CLAUDE_SESSION_ID}`, and `\$` an escaped, literal dollar sign.
pub fn render(skill: &Skill, args: &[String], env: &RenderEnv) -> Result<String, String> {
    let raw = fs::read_to_string(&skill.path)
        .map_err(|e| format!("cannot read `{}`: {e}", skill.path.display()))?;
    let (_, body) = super::parse_front_matter(&raw);

    const ESCAPED_DOLLAR: &str = "\u{0}CLAUDE_DOLLAR\u{0}";
    let mut out = body.replace("\\$", ESCAPED_DOLLAR);

    let skill_dir = skill
        .path
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    out = out.replace("${CLAUDE_SKILL_DIR}", &skill_dir);
    out = out.replace("${CLAUDE_PROJECT_DIR}", &env.project_dir);
    out = out.replace("${CLAUDE_SESSION_ID}", &env.session_id);

    out = out.replace("$ARGUMENTS", &args.join(" "));
    for (i, arg) in args.iter().enumerate() {
        out = out.replace(&format!("$ARGUMENTS[{i}]"), arg);
        out = out.replace(&format!("${}", i + 1), arg);
    }

    out = out.replace(ESCAPED_DOLLAR, "$");
    Ok(out)
}

/// A plain function pointer, not a closure: the caller keeps owning the
/// skill list and passes it back in on every call, so `as_tools` needs no
/// lifetime or `Arc` to hand a `ToolHandler`-shaped pair around
/// (`docs/omnix.md` 4.15).
pub type SkillCall = fn(&[Skill], &str, &Value) -> ToolOutcome;

/// `skills_list` and `skill_view`: past ten skills, a client lists names and
/// descriptions and views one body on demand instead of holding every
/// skill's text in the system prompt at once (`docs/omnix.md` 4.15).
pub fn as_tools(_skills: &[Skill]) -> (Vec<ToolSpec>, SkillCall) {
    let specs = vec![
        ToolSpec {
            name: "skills_list".into(),
            description: "Lists every available skill's name and description, nothing more.".into(),
            schema: json!({"type": "object", "properties": {}}),
            strict: false,
            parallel_safe: true,
        },
        ToolSpec {
            name: "skill_view".into(),
            description: "Renders one skill's full body by name.".into(),
            schema: json!({
                "type": "object",
                "properties": {"name": {"type": "string"}},
                "required": ["name"],
            }),
            strict: false,
            parallel_safe: true,
        },
    ];
    (specs, call_skill_tool)
}

fn call_skill_tool(skills: &[Skill], name: &str, args: &Value) -> ToolOutcome {
    match name {
        "skills_list" => ToolOutcome::Ok(json!(
            skills
                .iter()
                .map(|s| json!({"name": s.name, "description": s.description}))
                .collect::<Vec<_>>()
        )),
        "skill_view" => {
            // `skill` first: a hook or mod rewrites the call in Claude
            // Code's Skill shape (`permissions::claude_tool_inputs`).
            let Some(wanted) = args
                .get("skill")
                .or_else(|| args.get("name"))
                .and_then(Value::as_str)
            else {
                return ToolOutcome::Denied("`skill_view` needs a `name`".into());
            };
            let Some(skill) = skills.iter().find(|s| s.name == wanted) else {
                return ToolOutcome::Denied(format!("no skill named `{wanted}`"));
            };
            match render(skill, &[], &RenderEnv::default()) {
                Ok(body) => ToolOutcome::Ok(Value::String(body)),
                Err(e) => ToolOutcome::Denied(e),
            }
        }
        other => ToolOutcome::Denied(format!("unknown tool `{other}`")),
    }
}

/// Lets `as_tools`'s pair act as a `ToolHandler` on its own, for a caller
/// that wants to add the two skill tools to a run without also owning a
/// `LocalTools`.
pub struct SkillTools {
    pub skills: Vec<Skill>,
}

impl ToolHandler for SkillTools {
    fn specs(&self) -> Vec<ToolSpec> {
        as_tools(&self.skills).0
    }

    fn call(&self, name: &str, args: &Value) -> ToolOutcome {
        as_tools(&self.skills).1(&self.skills, name, args)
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
    fn a_project_skill_is_discovered_with_its_front_matter() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        fs::create_dir_all(repo.path().join(".git")).unwrap();
        write(
            &repo.path().join(".claude/skills/deploy/SKILL.md"),
            "---\ndescription: Ships the app\nuser-invocable: true\n---\nRun the deploy.",
        );

        let skills = discover(repo.path(), home.path());

        let deploy = skills.iter().find(|s| s.name == "deploy").unwrap();
        assert_eq!(deploy.description, "Ships the app");
        assert!(deploy.user_invocable);
        assert_eq!(deploy.body_len, "Run the deploy.".len());
    }

    #[test]
    fn a_home_skill_and_a_nested_skill_are_both_discovered() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        fs::create_dir_all(repo.path().join(".git")).unwrap();
        write(
            &home.path().join(".claude/skills/home-skill/SKILL.md"),
            "---\ndescription: from home\n---\nbody",
        );
        write(
            &repo.path().join("pkg/.claude/skills/nested/SKILL.md"),
            "---\ndescription: nested\n---\nbody",
        );

        let skills = discover(&repo.path().join("pkg"), home.path());

        assert!(skills.iter().any(|s| s.name == "home-skill"));
        assert!(skills.iter().any(|s| s.name == "nested"));
    }

    #[test]
    fn agents_skills_and_legacy_commands_are_both_discovered() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        fs::create_dir_all(repo.path().join(".git")).unwrap();
        write(
            &repo.path().join(".agents/skills/codex-skill/SKILL.md"),
            "---\ndescription: codex\n---\nbody",
        );
        write(
            &repo.path().join(".claude/commands/legacy.md"),
            "---\ndescription: an old command\n---\nrun $ARGUMENTS",
        );

        let skills = discover(repo.path(), home.path());

        assert!(skills.iter().any(|s| s.name == "codex-skill"));
        let legacy = skills.iter().find(|s| s.name == "legacy").unwrap();
        assert_eq!(legacy.description, "an old command");
    }

    #[test]
    fn rendering_substitutes_arguments_and_project_variables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SKILL.md");
        write(
            &path,
            "---\ndescription: d\n---\nHello $1, all: $ARGUMENTS, in ${CLAUDE_PROJECT_DIR}, escaped \\$1",
        );
        let skill = Skill {
            name: "greet".into(),
            description: "d".into(),
            path,
            disable_model_invocation: false,
            user_invocable: true,
            allowed_tools: vec![],
            paths: vec![],
            body_len: 0,
        };
        let env = RenderEnv {
            project_dir: "/repo".into(),
            session_id: "s1".into(),
        };

        let rendered = render(&skill, &["Yasser".to_string(), "second".to_string()], &env).unwrap();

        assert!(rendered.contains("Hello Yasser"));
        assert!(rendered.contains("all: Yasser second"));
        assert!(rendered.contains("in /repo"));
        assert!(rendered.contains("escaped $1"));
    }

    #[test]
    fn as_tools_exposes_a_list_and_a_view_tool() {
        let dir = tempfile::tempdir().unwrap();
        let skills = vec![Skill {
            name: "deploy".into(),
            description: "Ships the app".into(),
            path: dir.path().join("SKILL.md"),
            disable_model_invocation: false,
            user_invocable: true,
            allowed_tools: vec![],
            paths: vec![],
            body_len: 4,
        }];
        fs::write(
            &skills[0].path,
            "---\ndescription: Ships the app\n---\ndo it",
        )
        .unwrap();

        let (specs, call) = as_tools(&skills);

        assert_eq!(specs.len(), 2);
        let listed = call(&skills, "skills_list", &Value::Null);
        match listed {
            ToolOutcome::Ok(Value::Array(items)) => assert_eq!(items.len(), 1),
            other => panic!("expected an array, got {other:?}"),
        }
        let viewed = call(&skills, "skill_view", &json!({"name": "deploy"}));
        match viewed {
            ToolOutcome::Ok(Value::String(body)) => assert!(body.contains("do it")),
            other => panic!("expected the body, got {other:?}"),
        }
    }
}

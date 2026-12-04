//! A mod folder on disk: its manifest, its one module, the files it may
//! import and the times they last changed (`docs/omnix.md` 4.18).
//!
//! A mod is Claude Code's three files: `.claude-plugin/plugin.json`,
//! `hooks/hooks.json` naming the module under `modules`, and the module.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use serde_json::{Map, Value};

use super::transpile::SUFFIXES;

/// The manifest's file, relative to the mod folder.
pub const MANIFEST: &str = ".claude-plugin/plugin.json";
/// The hooks file naming the module.
pub const HOOKS: &str = "hooks/hooks.json";
/// The folder the engine writes declarations into on every load.
pub const TYPES_DIR: &str = ".claude-plugin/types";

/// The module names that resolve to the runtime shim (`atom`, `derive`,
/// `read`, `update`, `memberOf`).
pub const SHIM: [&str; 2] = ["claude-code", "omnix"];
/// The module names that resolve to the test harness (`omnix mods test`).
pub const TEST_SHIM: [&str; 2] = ["claude-code/test", "omnix/test"];

/// What `.claude-plugin/plugin.json` declares.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Manifest {
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    /// `types`: the mod's own contract file, relative to its folder.
    pub types: Option<String>,
    /// `userConfig`: each field's declaration as written.
    pub user_config: BTreeMap<String, Value>,
}

/// The `userConfig` kinds a field may declare.
const CONFIG_KINDS: [&str; 5] = ["string", "number", "boolean", "directory", "file"];

/// Reads and checks the manifest: every refusal it finds, or the manifest.
pub fn read_manifest(dir: &Path) -> Result<Manifest, Vec<String>> {
    let path = dir.join(MANIFEST);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| vec![format!("{MANIFEST} could not be read: {e}")])?;
    let value: Value =
        serde_json::from_str(&text).map_err(|e| vec![format!("{MANIFEST} is not JSON: {e}")])?;
    let Some(obj) = value.as_object() else {
        return Err(vec![format!("{MANIFEST} is not a JSON object")]);
    };
    let mut refusals = Vec::new();
    let text_field = |key: &str, refusals: &mut Vec<String>| match obj.get(key) {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            refusals.push(format!("{MANIFEST}: `{key}` is not a string"));
            None
        }
    };
    let name = text_field("name", &mut refusals);
    let version = text_field("version", &mut refusals);
    let description = text_field("description", &mut refusals);
    let types = text_field("types", &mut refusals);
    let name = match name {
        Some(name) if valid_name(&name) => name,
        Some(name) => {
            refusals.push(format!(
                "{MANIFEST}: `name` {name:?} is not 1 to 64 letters, digits, `-` or `_`"
            ));
            String::new()
        }
        None => {
            if !obj.contains_key("name") {
                refusals.push(format!("{MANIFEST} has no `name`"));
            }
            String::new()
        }
    };
    let mut user_config = BTreeMap::new();
    match obj.get("userConfig") {
        None => {}
        Some(Value::Object(fields)) => {
            for (key, field) in fields {
                match check_config_field(key, field) {
                    Ok(()) => {
                        user_config.insert(key.clone(), field.clone());
                    }
                    Err(e) => refusals.push(e),
                }
            }
        }
        Some(_) => refusals.push(format!("{MANIFEST}: `userConfig` is not an object")),
    }
    if let Some(types) = &types
        && !inside(dir, &dir.join(types))
    {
        refusals.push(format!(
            "{MANIFEST}: `types` {types:?} is outside the mod folder"
        ));
    }
    if refusals.is_empty() {
        Ok(Manifest {
            name,
            version,
            description,
            types,
            user_config,
        })
    } else {
        Err(refusals)
    }
}

fn check_config_field(key: &str, field: &Value) -> Result<(), String> {
    let Some(obj) = field.as_object() else {
        return Err(format!("{MANIFEST}: userConfig `{key}` is not an object"));
    };
    let Some(kind) = obj.get("type").and_then(Value::as_str) else {
        return Err(format!("{MANIFEST}: userConfig `{key}` has no `type`"));
    };
    if !CONFIG_KINDS.contains(&kind) {
        return Err(format!(
            "{MANIFEST}: userConfig `{key}` has the type {kind:?}, not one of {}",
            CONFIG_KINDS.join(", ")
        ));
    }
    if let Some(default) = obj.get("default")
        && !of_kind(kind, default)
    {
        return Err(format!(
            "{MANIFEST}: userConfig `{key}`'s default is not a {kind}"
        ));
    }
    if let Some(options) = obj.get("options") {
        let ok = kind == "string"
            && options
                .as_array()
                .is_some_and(|o| o.iter().all(Value::is_string));
        if !ok {
            return Err(format!(
                "{MANIFEST}: userConfig `{key}`'s options are not a list of strings on a string field"
            ));
        }
    }
    Ok(())
}

fn of_kind(kind: &str, value: &Value) -> bool {
    match kind {
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        _ => value.is_string(),
    }
}

/// The options `register(on, options)` receives: every declared field's
/// default, then `stored` (the settings' `pluginConfigs[<name>].options`)
/// over it where the kind fits and, for a field listing `options`, the
/// value is one of them (otherwise it counts as unset).
pub fn options(manifest: &Manifest, stored: Option<&Value>) -> Value {
    let mut out = Map::new();
    for (key, field) in &manifest.user_config {
        let kind = field["type"].as_str().unwrap_or("string");
        let allowed = |v: &Value| {
            of_kind(kind, v) && field["options"].as_array().is_none_or(|o| o.contains(v))
        };
        let value = stored
            .and_then(|s| s.get(key))
            .filter(|v| allowed(v))
            .or_else(|| field.get("default"))
            .cloned();
        if let Some(value) = value {
            out.insert(key.clone(), value);
        }
    }
    Value::Object(out)
}

/// A mod's name: 1 to 64 letters, digits, `-` and `_`, Claude Code's
/// `ToolSpec` name rule, since it prefixes `mcp__<mod>__<tool>`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The module `hooks/hooks.json` names under `modules` (a one entry list,
/// or the one path as a string), resolved from the hooks folder.
pub fn module_path(dir: &Path) -> Result<PathBuf, String> {
    let path = dir.join(HOOKS);
    let text =
        std::fs::read_to_string(&path).map_err(|e| format!("{HOOKS} could not be read: {e}"))?;
    let value: Value =
        serde_json::from_str(&text).map_err(|e| format!("{HOOKS} is not JSON: {e}"))?;
    let entry = match value.get("modules") {
        Some(Value::String(one)) => one.clone(),
        Some(Value::Array(list)) if list.len() == 1 => match &list[0] {
            Value::String(one) => one.clone(),
            _ => return Err(format!("{HOOKS}: `modules` holds something not a path")),
        },
        Some(Value::Array(list)) if list.is_empty() => {
            return Err(format!("{HOOKS}: `modules` is empty"));
        }
        Some(Value::Array(_)) => {
            return Err(format!("{HOOKS}: `modules` names more than one module"));
        }
        Some(_) => return Err(format!("{HOOKS}: `modules` is not a path")),
        None => return Err(format!("{HOOKS} names no module under `modules`")),
    };
    let module = normalize(&dir.join("hooks").join(&entry));
    if !inside(dir, &module) {
        return Err(format!(
            "{HOOKS}: the module {entry:?} is outside the mod folder"
        ));
    }
    let suffix = module.extension().and_then(|s| s.to_str()).unwrap_or("");
    if !SUFFIXES.contains(&suffix) {
        return Err(format!(
            "{HOOKS}: the module {entry:?} is not a .ts, .tsx, .js, .mjs or .jsx file"
        ));
    }
    // Only what the trust hash covers may run.
    if !loadable(dir, &module) {
        return Err(format!(
            "{HOOKS}: the module {entry:?} lies where a mod never loads from (node_modules, .git, .claude-plugin, a .d.ts file)"
        ));
    }
    if !module.is_file() {
        return Err(format!("{HOOKS}: the module {entry:?} does not exist"));
    }
    Ok(module)
}

/// Where an `import` lands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    /// `claude-code` or `omnix`: the runtime shim.
    Shim,
    /// `claude-code/test` or `omnix/test`: the test harness.
    TestShim,
    /// A file inside the mod folder.
    File(PathBuf),
}

/// Resolves `spec` imported from `from`, a file of the mod at `root`: the
/// shim names, or a relative path inside the folder, tried as written and
/// then with each module suffix and as a folder's `index`. Anything else,
/// a bare package name or a path outside the folder, is refused.
pub fn resolve(root: &Path, from: &Path, spec: &str) -> Result<Resolved, String> {
    if SHIM.contains(&spec) {
        return Ok(Resolved::Shim);
    }
    if TEST_SHIM.contains(&spec) {
        return Ok(Resolved::TestShim);
    }
    if !(spec.starts_with("./") || spec.starts_with("../")) {
        return Err(format!(
            "`{spec}` is not a file of the mod (only `claude-code`, `omnix` and relative paths inside the folder import)"
        ));
    }
    let base = from.parent().unwrap_or(root);
    let joined = normalize(&base.join(spec));
    if !inside(root, &joined) {
        return Err(format!("`{spec}` is outside the mod folder"));
    }
    let mut tries = vec![joined.clone()];
    for suffix in SUFFIXES {
        tries.push(append(&joined, suffix));
    }
    for suffix in SUFFIXES {
        tries.push(joined.join(format!("index.{suffix}")));
    }
    for candidate in tries {
        let suffix = candidate.extension().and_then(|s| s.to_str()).unwrap_or("");
        if candidate.is_file() && SUFFIXES.contains(&suffix) {
            if !loadable(root, &candidate) {
                return Err(format!(
                    "`{spec}` lies where a mod never loads from (node_modules, .git, .claude-plugin, a .d.ts file)"
                ));
            }
            // Checked where it lands: a link with a module suffix inside the
            // folder may lead out of it.
            let landed = std::fs::canonicalize(&candidate)
                .map_err(|e| format!("`{spec}` could not be read: {e}"))?;
            let root = std::fs::canonicalize(root)
                .map_err(|e| format!("the mod folder could not be read: {e}"))?;
            if !lexically_inside(&root, &landed) {
                return Err(format!("`{spec}` is outside the mod folder"));
            }
            return Ok(Resolved::File(candidate));
        }
    }
    Err(format!("`{spec}` names no module file in the mod folder"))
}

fn append(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".");
    s.push(suffix);
    PathBuf::from(s)
}

/// `.` dropped and `..` resolved, without touching the disk. A `..` with no
/// folder before it to undo stays in a relative path (`../x` is not `x`)
/// and is dropped after a root.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                None | Some(Component::ParentDir) => out.push(".."),
                Some(_) => {}
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Whether `path` lies in `root` (both normalised, letter case ignored on
/// Windows), and still does where it lands on disk: the deepest part of
/// each that exists is resolved through every link (a junction on
/// Windows) and the rest appended, so a link inside the folder cannot lead
/// out of it, not even to a file that does not exist yet. A link whose
/// target is missing is never inside.
pub fn inside(root: &Path, path: &Path) -> bool {
    if !lexically_inside(root, path) {
        return false;
    }
    match (landing(root), landing(path)) {
        (Some(root), Some(path)) => lexically_inside(&root, &path),
        _ => false,
    }
}

/// Where `path` lands, when it lands inside `root` (`inside`): the path to
/// act on, so a write never makes a folder on the way the system would
/// not walk. On Windows it carries the verbatim prefix (`mods::plain`
/// spells it plain).
pub fn landed_inside(root: &Path, path: &Path) -> Option<PathBuf> {
    if !inside(root, path) {
        return None;
    }
    landing(path)
}

/// Where `path` lands: its deepest existing ancestor resolved, the rest
/// appended; `None` when a dangling link stands on the way.
fn landing(path: &Path) -> Option<PathBuf> {
    // The path as the system resolves it: a `..` after a link climbs out
    // of where the link points, so nothing is resolved lexically first.
    let mut existing = path.to_path_buf();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(found) = std::fs::canonicalize(&existing) {
            let mut out = found;
            for part in rest.iter().rev() {
                if part == ".." {
                    out.pop();
                } else if part != "." {
                    out.push(part);
                }
            }
            return Some(out);
        }
        // There, yet unresolvable: a link to nothing, which a write would
        // follow wherever it points.
        if std::fs::symlink_metadata(&existing).is_ok() {
            return None;
        }
        let Some(last) = existing.components().next_back() else {
            return Some(normalize(path));
        };
        rest.push(last.as_os_str().to_os_string());
        if !existing.pop() {
            return Some(normalize(path));
        }
    }
}

/// The folders a mod's modules never load from, and so the trust hash
/// never reads: `node_modules`, `.git` and `.claude-plugin` (the
/// declarations the engine writes).
const NEVER_LOADED: [&str; 3] = ["node_modules", ".git", ".claude-plugin"];

/// Whether `path`, a file under the mod folder `root`, is one a module may
/// load: a module suffix, no declaration file (`*.d.ts`), nothing under
/// `NEVER_LOADED`. The trust hash covers exactly these.
pub fn loadable(root: &Path, path: &Path) -> bool {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let suffix = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    SUFFIXES.contains(&suffix)
        && !name.ends_with(".d.ts")
        && !rel.components().any(|c| {
            NEVER_LOADED
                .iter()
                .any(|n| c.as_os_str().eq_ignore_ascii_case(n))
        })
}

fn lexically_inside(root: &Path, path: &Path) -> bool {
    let root = normalize(root);
    let path = normalize(path);
    if cfg!(windows) {
        let lower = |p: &Path| p.to_string_lossy().to_lowercase().replace('/', "\\");
        let (r, p) = (lower(&root), lower(&path));
        p == r || p.starts_with(&format!("{}\\", r.trim_end_matches('\\')))
    } else {
        path.starts_with(&root)
    }
}

/// The mod folders under `dir`: `dir` itself when it holds a manifest, else
/// each child folder that does, sorted by name.
pub fn scan(dir: &Path) -> Vec<PathBuf> {
    if dir.join(MANIFEST).is_file() {
        return vec![dir.to_path_buf()];
    }
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.join(MANIFEST).is_file())
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// Every file of the mod a reload watches, with its last change: the
/// manifest, the hooks file and every module file under the folder (never
/// the declarations the engine writes, never `node_modules`), at most 2000.
pub fn stamps(dir: &Path) -> BTreeMap<PathBuf, SystemTime> {
    walk(dir, STAMP_CAP).0
}

/// How many files a mod folder's walk reads.
pub const STAMP_CAP: usize = 2000;

/// Every file `resolve` may load under `dir` (`loadable`), with the
/// manifest and `hooks/hooks.json`, sorted; `None` past `STAMP_CAP`, so a
/// folder too large to read whole is never hashed as if it were read.
pub fn hashed_files(dir: &Path) -> Option<Vec<PathBuf>> {
    let (all, over) = walk(dir, usize::MAX);
    if over || all.len() > STAMP_CAP {
        return None;
    }
    let manifest = dir.join(MANIFEST);
    let hooks = dir.join(HOOKS);
    Some(
        all.into_keys()
            .filter(|p| loadable(dir, p) || *p == manifest || *p == hooks)
            .collect(),
    )
}

/// The module and JSON files under `dir`, at most `cap`, and whether more
/// were left.
fn walk(dir: &Path, cap: usize) -> (BTreeMap<PathBuf, SystemTime>, bool) {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(folder) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            if out.len() >= cap {
                return (out, true);
            }
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().to_string();
            if meta.is_dir() {
                let skip = name == "node_modules"
                    || name == ".git"
                    || path.ends_with(Path::new(TYPES_DIR));
                if !skip {
                    stack.push(path);
                }
                continue;
            }
            let suffix = path.extension().and_then(|s| s.to_str()).unwrap_or("");
            if SUFFIXES.contains(&suffix) || suffix == "json" {
                if path.ends_with("tsconfig.json") || name.ends_with(".d.ts") {
                    continue;
                }
                out.insert(path, meta.modified().unwrap_or(SystemTime::UNIX_EPOCH));
            }
        }
    }
    (out, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_module_under_node_modules_is_refused() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("node_modules")).unwrap();
        std::fs::create_dir_all(root.path().join("hooks")).unwrap();
        std::fs::write(
            root.path().join("node_modules/x.js"),
            "export const register = () => {}",
        )
        .unwrap();
        std::fs::write(
            root.path().join(HOOKS),
            r#"{"modules": "../node_modules/x.js"}"#,
        )
        .unwrap();
        let err = module_path(root.path()).unwrap_err();
        assert!(err.contains("never loads from"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn a_dot_dot_after_a_link_is_judged_where_the_system_lands() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(outside.path().join("inner")).unwrap();
        std::fs::write(outside.path().join("passwd"), "secret").unwrap();
        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path().join("inner"), root.path().join("link")).unwrap();
        std::fs::write(root.path().join("passwd"), "mine").unwrap();
        assert!(!inside(root.path(), &root.path().join("link/../passwd")));
        assert!(!inside(root.path(), &root.path().join("link/../new.txt")));
        assert!(inside(root.path(), &root.path().join("a/../passwd")));
    }

    #[test]
    fn an_import_under_node_modules_or_of_a_declaration_is_refused() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("node_modules/x")).unwrap();
        std::fs::write(root.path().join("node_modules/x/index.js"), "export {}").unwrap();
        std::fs::write(root.path().join("api.d.ts"), "export {}").unwrap();
        let from = root.path().join("register.ts");
        for spec in [
            "./node_modules/x/index.js",
            "./node_modules/x",
            "./api.d.ts",
        ] {
            let err = resolve(root.path(), &from, spec).unwrap_err();
            assert!(err.contains("never loads from"), "{spec}: {err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_file_under_a_link_out_or_a_dangling_link_is_not_inside() {
        let outside = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("link")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("gone"), root.path().join("dangling"))
            .unwrap();
        assert!(!inside(root.path(), &root.path().join("link/new/x")));
        assert!(!inside(root.path(), &root.path().join("link")));
        assert!(!inside(root.path(), &root.path().join("dangling")));
        assert!(inside(root.path(), &root.path().join("new/x")));
    }

    #[cfg(windows)]
    #[test]
    fn a_missing_file_under_a_junction_out_is_not_inside() {
        let outside = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let link = root.path().join("link");
        let made = crate::process::command("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(outside.path())
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        assert!(!inside(root.path(), &link.join("new").join("x")));
        assert!(inside(root.path(), &root.path().join("new").join("x")));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_with_a_module_suffix_leading_out_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.ts"), "export const x = 1").unwrap();
        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.ts"), root.path().join("lib.ts"))
            .unwrap();
        let from = root.path().join("register.ts");
        let err = resolve(root.path(), &from, "./lib").unwrap_err();
        assert!(err.contains("outside the mod folder"), "{err}");
        let err = resolve(root.path(), &from, "./lib.ts").unwrap_err();
        assert!(err.contains("outside the mod folder"), "{err}");
    }

    fn write(dir: &Path, rel: &str, text: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn mod_folder() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            MANIFEST,
            r#"{"name": "guard", "version": "1.0.0"}"#,
        );
        write(dir.path(), HOOKS, r#"{"modules": ["./register.ts"]}"#);
        write(
            dir.path(),
            "hooks/register.ts",
            "export const register = () => {}",
        );
        write(dir.path(), "hooks/lib/util.ts", "export const x = 1");
        dir
    }

    #[test]
    fn a_manifest_and_its_module_are_read() {
        let dir = mod_folder();
        let m = read_manifest(dir.path()).unwrap();
        assert_eq!(m.name, "guard");
        assert_eq!(m.version.as_deref(), Some("1.0.0"));
        let module = module_path(dir.path()).unwrap();
        assert!(module.ends_with("register.ts"));
    }

    #[test]
    fn a_leading_dot_dot_stays_in_a_relative_path() {
        assert_eq!(normalize(Path::new("../a/./b")), Path::new("../a/b"));
        assert_eq!(normalize(Path::new("a/../../b")), Path::new("../b"));
        assert_eq!(normalize(Path::new("../../a/..")), Path::new("../.."));
    }

    /// `--mod-dir ../clone/mods` names the folder relative to the working
    /// folder through `..`; its module is inside it.
    #[test]
    fn a_mod_folder_named_through_dot_dot_loads_its_module() {
        let dir = mod_folder();
        let cwd = std::env::current_dir().unwrap();
        let (Some(Component::Prefix(a)), Some(Component::Prefix(b))) =
            (cwd.components().next(), dir.path().components().next())
        else {
            // Off Windows both start at `/`.
            return check_relative(&cwd, dir.path());
        };
        if a != b {
            return; // another drive: no relative path reaches it
        }
        check_relative(&cwd, dir.path());
    }

    fn check_relative(cwd: &Path, dir: &Path) {
        let up = cwd
            .components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .count();
        let mut relative = PathBuf::new();
        for _ in 0..up {
            relative.push("..");
        }
        for part in dir.components() {
            if let Component::Normal(p) = part {
                relative.push(p);
            }
        }
        assert!(relative.starts_with(".."));
        let module = module_path(&relative).unwrap();
        assert!(module.ends_with("register.ts"), "{module:?}");
        assert!(module.is_file(), "{module:?}");
    }

    #[test]
    fn a_field_of_the_wrong_kind_is_refused() {
        let dir = mod_folder();
        write(
            dir.path(),
            MANIFEST,
            r#"{"name": 3, "userConfig": {"a": {"type": "color"}, "b": {"type": "number", "default": "x"}}}"#,
        );
        let refusals = read_manifest(dir.path()).unwrap_err();
        assert!(
            refusals
                .iter()
                .any(|r| r.contains("`name` is not a string"))
        );
        assert!(refusals.iter().any(|r| r.contains("\"color\"")));
        assert!(
            refusals
                .iter()
                .any(|r| r.contains("default is not a number"))
        );
    }

    #[test]
    fn imports_resolve_inside_the_folder_only() {
        let dir = mod_folder();
        let from = dir.path().join("hooks/register.ts");
        assert_eq!(
            resolve(dir.path(), &from, "claude-code").unwrap(),
            Resolved::Shim
        );
        assert_eq!(resolve(dir.path(), &from, "omnix").unwrap(), Resolved::Shim);
        assert_eq!(
            resolve(dir.path(), &from, "omnix/test").unwrap(),
            Resolved::TestShim
        );
        let Resolved::File(f) = resolve(dir.path(), &from, "./lib/util").unwrap() else {
            panic!()
        };
        assert!(f.ends_with("util.ts"));
        assert!(
            resolve(dir.path(), &from, "../../outside")
                .unwrap_err()
                .contains("outside")
        );
        assert!(resolve(dir.path(), &from, "lodash").is_err());
        assert!(resolve(dir.path(), &from, "./missing").is_err());
    }

    #[test]
    fn options_fill_defaults_and_drop_values_outside_the_list() {
        let m = Manifest {
            name: "x".into(),
            user_config: [
                (
                    "mode".to_string(),
                    serde_json::json!({"type": "string", "default": "auto", "options": ["auto", "off"]}),
                ),
                (
                    "n".to_string(),
                    serde_json::json!({"type": "number", "default": 2}),
                ),
            ]
            .into_iter()
            .collect(),
            ..Manifest::default()
        };
        let stored = serde_json::json!({"mode": "loud", "n": 5});
        assert_eq!(
            options(&m, Some(&stored)),
            serde_json::json!({"mode": "auto", "n": 5})
        );
    }

    #[test]
    fn scan_finds_one_mod_or_a_folder_of_them() {
        let one = mod_folder();
        assert_eq!(scan(one.path()), vec![one.path().to_path_buf()]);
        let many = tempfile::tempdir().unwrap();
        for name in ["b", "a"] {
            write(&many.path().join(name), MANIFEST, r#"{"name": "x"}"#);
        }
        let found = scan(many.path());
        assert!(found[0].ends_with("a") && found[1].ends_with("b"));
    }
}

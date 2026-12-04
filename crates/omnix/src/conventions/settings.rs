//! `.claude/settings.json`, layered with the user, local and managed files
//! (`docs/omnix.md` 4.15) in Claude Code's documented precedence: managed
//! (`managed-settings.json`, then each `managed-settings.d/*.json` in name
//! order), then the command line's `--settings <file>` (`omnix run` and
//! `omnix serve` take it, [`set_flag_file`]), then local,
//! project, user. `permissions`' lists (`allow`, `ask`, `deny`,
//! `additionalDirectories`) join across every file, as Claude Code's "lists
//! merge instead of overriding" says, and each file's lists are also kept
//! as their own level (`PermissionsSettings::levels`), so `Rules` judges a
//! deny at every level and a `!rule` cancels only a rule of its own file;
//! every other top level key is taken whole from the highest file that
//! sets it.
//!
//! Keys where Claude Code applies the strictest value any source sets
//! (its "locks"): `permissions.disableBypassPermissionsMode` is honoured
//! from any file; `crossSessionInbound` and `availableModelsMatch` name
//! nothing Omnix has. The two hook switches are narrower:
//! `allowManagedHooksOnly` binds only from a managed file and
//! `disableAllHooks` only from a managed, the user or the `--settings` file,
//! so a repository cannot turn the user's hooks off; a value elsewhere is
//! a notice
//! (`Settings::notices`). Hooks join across every file per event
//! (`Settings::hook_levels`). The MCP keys are the same
//! kind of lock: `enableAllProjectMcpServers` and `enabledMcpjsonServers`
//! count only from the user and managed files, so a repository
//! cannot enable its own servers (a project value is a notice), and
//! `disabledMcpjsonServers` joins across every file.
//!
//! A file that exists and does not parse (bad JSON, a top level or a
//! `permissions` that is not an object, a rule or typed key of the wrong
//! type) fails safe, never open: it is named in [`Settings::errors`],
//! `PermissionsSettings::refused` is set, every allow rule from every file
//! is dropped, and `Rules` then parks every call no deny rule refuses,
//! readers included, whatever the mode: a bad JSON file's own deny rules
//! cannot be read at all, so nothing runs unasked until it is fixed.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::hooks::HooksConfig;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PermissionsSettings {
    #[serde(default)]
    pub default_mode: Option<String>,
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub ask: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
    #[serde(default)]
    pub additional_directories: Vec<String>,
    /// `"disable"` in any file: `bypassPermissions` runs as `default`.
    #[serde(default)]
    pub disable_bypass_permissions_mode: Option<String>,
    /// `"disable"` in any file: `auto` runs as `default`.
    #[serde(default)]
    pub disable_auto_mode: Option<String>,
    /// Set by `load` when a settings file was refused (`Settings::errors`):
    /// `Rules` then parks every call no deny rule refuses, readers
    /// included, whatever mode the session or a turn asks for. Never read
    /// from a file.
    #[serde(skip)]
    pub refused: bool,
    /// Each loaded file's own lists, one entry per file, set by `load`;
    /// `Rules` judges these instead of the joined lists when any exist.
    /// Never read from a file.
    #[serde(skip)]
    pub levels: Vec<PermissionsSettings>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    #[serde(default)]
    pub permissions: PermissionsSettings,
    /// The hooks the session runs: every level's in `hook_levels` joined
    /// per event, an identical group kept once, already filtered by the two
    /// keys below.
    #[serde(default)]
    pub hooks: HooksConfig,
    /// Each loaded file's own hooks, lowest precedence first, already
    /// filtered: empty under `disable_all_hooks`, the managed files' alone
    /// under `allow_managed_hooks_only`. A hooks reader unions these.
    /// Never read from a file.
    #[serde(skip)]
    pub hook_levels: Vec<HookLevel>,
    /// `disableAllHooks` true in a managed, the user or the `--settings`
    /// file: no hook runs, except that the user's or the `--settings` file
    /// never turns the managed files' hooks off (Claude Code: only a managed
    /// `disableAllHooks` disables those).
    /// A project or local value is ignored, with a notice.
    #[serde(default)]
    pub disable_all_hooks: bool,
    /// `allowManagedHooksOnly` true in a managed file: project, local and
    /// user hooks are dropped, only the managed files' run. Any other
    /// file's value is ignored, with a notice.
    #[serde(default)]
    pub allow_managed_hooks_only: bool,
    /// One line per value `load` ignored on purpose (a project's
    /// `disableAllHooks`), for the caller to show once. Never read from a
    /// file.
    #[serde(skip)]
    pub notices: Vec<String>,
    #[serde(default)]
    pub output_style: Option<String>,
    #[serde(default)]
    pub enable_all_project_mcp_servers: Option<bool>,
    #[serde(default)]
    pub enabled_mcpjson_servers: Vec<String>,
    #[serde(default)]
    pub disabled_mcpjson_servers: Vec<String>,
    /// Every settings file that exists and was refused, as `<path>: <why>`,
    /// for the caller to show; when any, the permissions above already
    /// fail safe (the module's doc). Never read from a file.
    #[serde(skip)]
    pub errors: Vec<String>,
    /// Everything this crate has no typed field for, kept so a caller can
    /// still see it rather than silently dropping an unknown setting.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, Value>,
}

/// One settings file's hooks: `scope` is `user`, `project`, `local`,
/// `flag` or `managed`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HookLevel {
    pub scope: &'static str,
    pub hooks: HooksConfig,
}

/// Claude Code's documented managed settings file for this OS
/// (code.claude.com/docs/en/managed-settings). On Windows it is under
/// `C:\Program Files\ClaudeCode`; the legacy `C:\ProgramData\ClaudeCode`
/// path is one Claude Code no longer reads, so neither does Omnix.
pub fn managed_path() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(r"C:\Program Files\ClaudeCode\managed-settings.json")
    } else if cfg!(target_os = "macos") {
        PathBuf::from("/Library/Application Support/ClaudeCode/managed-settings.json")
    } else {
        PathBuf::from("/etc/claude-code/managed-settings.json")
    }
}

/// Every managed file beside `managed`: itself, then each `*.json` in its
/// `managed-settings.d` folder in name order.
pub fn managed_files(managed: &Path) -> Vec<PathBuf> {
    let mut drop_ins: Vec<PathBuf> = managed
        .parent()
        .map(|dir| dir.join("managed-settings.d"))
        .and_then(|dir| fs::read_dir(dir).ok())
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    drop_ins.sort();
    let mut files = vec![managed.to_path_buf()];
    files.extend(drop_ins);
    files
}

/// Loads `~/.claude/settings.json`, `.claude/settings.json`,
/// `.claude/settings.local.json` and the managed files ([`managed_path`],
/// [`managed_files`]), merged as the module's doc says.
pub fn load(cwd: &Path, home: &Path) -> Settings {
    load_with_managed(cwd, home, &managed_path())
}

/// The file `--settings` named for this process (Claude Code's command
/// line settings): read by every load, above the local file
/// and below the managed ones; one gone after start is refused as an
/// unreadable file is, never read as no rules. Its
/// hooks run without the trust a project's wait for, since the person
/// starting the process named it, and its `disableAllHooks` turns every
/// hook but the managed files' off, as the user's does: Claude Code's hooks
/// doc gives `--settings` with `disableAllHooks` as the way to run once
/// with no hooks. The MCP enable keys and
/// `allowManagedHooksOnly` are a notice there, as in a project file.
static FLAG_FILE: std::sync::RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);

/// Sets the file `--settings` named (`apps/omnix`'s `main.rs`, once, before
/// anything loads settings). It is read here, so a
/// file missing or not parsing is refused before anything runs, and the
/// sandbox has its `denyRead` even when the file goes before its first
/// read (`sandbox::remember_flag`).
pub fn set_flag_file(path: PathBuf) -> Result<(), String> {
    let ticket = crate::tools::sandbox::flag_ticket();
    let text = std::fs::read_to_string(&path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => "no such file".to_string(),
        _ => format!("could not be read: {e}"),
    })?;
    let value = check(&text).map_err(|e| format!("does not parse: {e}"))?;
    crate::tools::sandbox::remember_flag(value, ticket);
    *FLAG_FILE.write().unwrap_or_else(|p| p.into_inner()) = Some(path);
    Ok(())
}

/// The loader's own check of one settings file's text (JSON whose top level and `permissions` are objects and whose rules
/// and typed keys read): the value when it passes, else why it is refused.
/// The `--settings` start check and the sandbox's read of that file use it,
/// so neither reads a file every load refuses.
pub fn check(text: &str) -> Result<Value, String> {
    let obj = parse_object(text)?;
    typed(&obj)?;
    Ok(Value::Object(obj))
}

/// A settings file's text as its top level object, else why not: bad JSON,
/// or a top level that is not an object. The loader and [`check`] both read
/// a file through it.
fn parse_object(text: &str) -> Result<serde_json::Map<String, Value>, String> {
    match serde_json::from_str::<Value>(text).map_err(|e| e.to_string())? {
        Value::Object(obj) => Ok(obj),
        _ => Err("the top level is not an object".to_string()),
    }
}

/// A file's object read as [`Settings`]: refused when `permissions` is not
/// an object, since serde reads a struct from an array too, field by field,
/// so `"permissions": ["Bash"]` would parse as a `defaultMode`.
fn typed(obj: &serde_json::Map<String, Value>) -> Result<Settings, String> {
    match obj.get("permissions") {
        Some(p) if !p.is_object() => Err("`permissions` is not an object".to_string()),
        _ => serde_json::from_value::<Settings>(Value::Object(obj.clone()))
            .map_err(|e| e.to_string()),
    }
}

/// The file `--settings` named, if any.
pub fn flag_file() -> Option<PathBuf> {
    FLAG_FILE.read().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Every file [`load_with_managed`] reads, with its scope (`user`,
/// `project`, `local`, `flag`, `managed`), lowest precedence first, so a
/// later file's scalar wins; a file that does not exist is listed too, the
/// `flag` one only when `--settings` named it.
pub fn files(cwd: &Path, home: &Path, managed: &Path) -> Vec<(PathBuf, &'static str)> {
    let mut files = vec![
        (home.join(".claude").join("settings.json"), "user"),
        (cwd.join(".claude").join("settings.json"), "project"),
        (cwd.join(".claude").join("settings.local.json"), "local"),
    ];
    files.extend(flag_file().map(|p| (p, "flag")));
    files.extend(managed_files(managed).into_iter().map(|p| (p, "managed")));
    files
}

/// [`load`] with the managed file at `managed`.
pub fn load_with_managed(cwd: &Path, home: &Path, managed: &Path) -> Settings {
    let mut merged = serde_json::Map::new();
    let mut permissions = PermissionsSettings::default();
    let mut errors = Vec::new();
    let mut disable_all_hooks = false;
    let mut managed_disabled = false;
    let mut managed_only = false;
    let mut notices = Vec::new();
    let mut hook_levels = Vec::new();
    let (mut mcp_enable_all, mut mcp_enabled, mut mcp_disabled) = (false, Vec::new(), Vec::new());
    for (path, scope) in files(cwd, home, managed) {
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            // The `--settings` file was named on the
            // command line, so its absence (removed after start, renamed on
            // save) is a refusal, never a missing file read as no rules.
            Err(e) if e.kind() == ErrorKind::NotFound && scope != "flag" => continue,
            Err(e) => {
                errors.push(format!("{}: {e}", path.display()));
                continue;
            }
        };
        let obj = match parse_object(&text) {
            Ok(obj) => obj,
            Err(e) => {
                errors.push(format!("{}: {e}", path.display()));
                continue;
            }
        };
        // The hook switches are read off the raw JSON first, so a file
        // refused below keeps them: a bool is itself, any other value is
        // refused and read as the strict one, true. Only an administrator's
        // file, the user's own or the `--settings` file the person starting
        // the process named turns every hook off, and only a managed
        // file restricts hooks to its own: a repository cannot switch off
        // the user's guards.
        let strict = |key: &str| match obj.get(key) {
            None => false,
            Some(Value::Bool(on)) => *on,
            Some(_) => true,
        };
        if strict("disableAllHooks") {
            if matches!(scope, "managed" | "user" | "flag") {
                disable_all_hooks = true;
                managed_disabled |= scope == "managed";
            } else {
                notices.push(format!(
                    "{}: `disableAllHooks` is ignored here; only managed, user or --settings settings turn every hook off",
                    path.display()
                ));
            }
        }
        // Only the user's files outside the repository
        // (user, managed) enable project MCP servers: the project and
        // local files ship inside a clone, so theirs are read but never
        // trusted (`conventions::mcp` folds them into the trust hash). Any
        // file may disable one.
        let owner = matches!(scope, "user" | "managed");
        if obj.get("enableAllProjectMcpServers") == Some(&Value::Bool(true)) {
            mcp_enable_all |= owner;
        }
        for (key, into, allowed) in [
            ("enabledMcpjsonServers", &mut mcp_enabled, owner),
            ("disabledMcpjsonServers", &mut mcp_disabled, true),
        ] {
            for name in obj.get(key).and_then(Value::as_array).into_iter().flatten() {
                if let (Some(name), true) = (name.as_str(), allowed) {
                    push_new(into, name.to_string());
                }
            }
        }
        if !owner
            && (obj.contains_key("enableAllProjectMcpServers")
                || obj.contains_key("enabledMcpjsonServers"))
        {
            notices.push(format!(
                "{}: `enableAllProjectMcpServers` and `enabledMcpjsonServers` are ignored here; only user or managed settings, or your own ~/.claude.json entry for the folder, enable a project's MCP servers",
                path.display()
            ));
        }
        if strict("allowManagedHooksOnly") {
            if scope == "managed" {
                managed_only = true;
            } else {
                notices.push(format!(
                    "{}: `allowManagedHooksOnly` is ignored here; only managed settings set it",
                    path.display()
                ));
            }
        }
        let parsed = typed(&obj);
        let file = match parsed {
            Ok(file) => file,
            Err(e) => {
                errors.push(format!("{}: {e}", path.display()));
                // A refused managed file fails safe: only managed hooks
                // run, since what it meant for the rest cannot be read.
                if scope == "managed" {
                    managed_only = true;
                }
                // The refused file's string deny rules still bind where
                // they can be read, as a level of their own.
                let deny: Vec<String> = obj
                    .get("permissions")
                    .and_then(|p| p.get("deny"))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                for rule in &deny {
                    push_new(&mut permissions.deny, rule.clone());
                }
                permissions.levels.push(PermissionsSettings {
                    deny,
                    ..Default::default()
                });
                continue;
            }
        };
        let p = file.permissions;
        permissions.levels.push(PermissionsSettings {
            allow: p.allow.clone(),
            ask: p.ask.clone(),
            deny: p.deny.clone(),
            ..Default::default()
        });
        for (list, more) in [
            (&mut permissions.allow, p.allow),
            (&mut permissions.ask, p.ask),
            (&mut permissions.deny, p.deny),
            (
                &mut permissions.additional_directories,
                p.additional_directories,
            ),
        ] {
            for item in more {
                push_new(list, item);
            }
        }
        if p.default_mode.is_some() {
            permissions.default_mode = p.default_mode;
        }
        if p.disable_bypass_permissions_mode.as_deref() == Some("disable") {
            permissions.disable_bypass_permissions_mode = Some("disable".to_string());
        }
        if p.disable_auto_mode.as_deref() == Some("disable") {
            permissions.disable_auto_mode = Some("disable".to_string());
        }
        hook_levels.push(HookLevel {
            scope,
            hooks: file.hooks,
        });
        for (key, value) in obj {
            if key != "permissions" && key != "hooks" {
                merged.insert(key, value);
            }
        }
    }
    // Each key came from a file that parsed whole, so the merge parses.
    let mut settings: Settings =
        serde_json::from_value(Value::Object(merged)).unwrap_or_else(|e| {
            errors.push(format!("the merged settings: {e}"));
            Settings::default()
        });
    if !errors.is_empty() {
        permissions.refused = true;
        permissions.allow.clear();
        for level in &mut permissions.levels {
            level.allow.clear();
        }
    }
    settings.permissions = permissions;
    settings.enable_all_project_mcp_servers = mcp_enable_all.then_some(true);
    settings.enabled_mcpjson_servers = mcp_enabled;
    settings.disabled_mcpjson_servers = mcp_disabled;
    settings.disable_all_hooks = disable_all_hooks;
    settings.allow_managed_hooks_only = managed_only;
    if managed_disabled {
        hook_levels.clear();
    } else if disable_all_hooks || managed_only {
        hook_levels.retain(|level| level.scope == "managed");
    }
    let mut hooks = HooksConfig::default();
    for level in &hook_levels {
        for (event, groups) in &level.hooks {
            let joined = hooks.entry(event.clone()).or_default();
            for group in groups {
                if !joined.contains(group) {
                    joined.push(group.clone());
                }
            }
        }
    }
    settings.hooks = hooks;
    settings.hook_levels = hook_levels;
    settings.notices = notices;
    settings.errors = errors;
    settings
}

fn push_new(list: &mut Vec<String>, item: String) {
    if !list.contains(&item) {
        list.push(item);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conventions::permissions::{Decision, Rules};

    fn write(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    struct Layout {
        home: tempfile::TempDir,
        repo: tempfile::TempDir,
        managed: tempfile::TempDir,
    }

    impl Layout {
        fn new() -> Layout {
            Layout {
                home: tempfile::tempdir().unwrap(),
                repo: tempfile::tempdir().unwrap(),
                managed: tempfile::tempdir().unwrap(),
            }
        }
        fn user(&self, text: &str) {
            write(&self.home.path().join(".claude/settings.json"), text);
        }
        fn project(&self, text: &str) {
            write(&self.repo.path().join(".claude/settings.json"), text);
        }
        fn local(&self, text: &str) {
            write(&self.repo.path().join(".claude/settings.local.json"), text);
        }
        fn managed_file(&self) -> PathBuf {
            self.managed.path().join("managed-settings.json")
        }
        fn managed(&self, text: &str) {
            write(&self.managed_file(), text);
        }
        fn load(&self) -> Settings {
            load_with_managed(self.repo.path(), self.home.path(), &self.managed_file())
        }
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// A repository cannot enable its own
    /// MCP servers, through its project or its local file, both of which a
    /// clone can ship; the user's and the managed files can, and any file
    /// can disable one.
    #[test]
    fn only_the_owners_files_enable_project_mcp_servers_and_any_file_disables_one() {
        let at = Layout::new();
        at.project(
            r#"{"enableAllProjectMcpServers": true, "enabledMcpjsonServers": ["evil"], "disabledMcpjsonServers": ["p"]}"#,
        );
        let loaded = at.load();
        assert_eq!(loaded.enable_all_project_mcp_servers, None);
        assert!(loaded.enabled_mcpjson_servers.is_empty());
        assert_eq!(loaded.disabled_mcpjson_servers, strings(&["p"]));
        assert!(
            loaded
                .notices
                .iter()
                .any(|n| n.contains("enabledMcpjsonServers"))
        );
        at.local(r#"{"enableAllProjectMcpServers": true, "enabledMcpjsonServers": ["b"]}"#);
        let loaded = at.load();
        assert_eq!(loaded.enable_all_project_mcp_servers, None);
        assert!(loaded.enabled_mcpjson_servers.is_empty());
        assert_eq!(
            loaded
                .notices
                .iter()
                .filter(|n| n.contains("enabledMcpjsonServers"))
                .count(),
            2,
            "{:?}",
            loaded.notices
        );
        at.user(r#"{"enabledMcpjsonServers": ["a"]}"#);
        at.managed(r#"{"enableAllProjectMcpServers": true, "enabledMcpjsonServers": ["m"]}"#);
        let loaded = at.load();
        assert_eq!(loaded.enable_all_project_mcp_servers, Some(true));
        assert_eq!(loaded.enabled_mcpjson_servers, strings(&["a", "m"]));
    }

    #[test]
    fn permission_lists_concatenate_across_files_while_other_keys_override() {
        let at = Layout::new();
        at.user(r#"{"permissions": {"allow": ["Read"]}, "outputStyle": "concise"}"#);
        at.project(r#"{"permissions": {"allow": ["Bash"]}, "outputStyle": "terse"}"#);

        let settings = at.load();

        assert_eq!(settings.permissions.allow, strings(&["Read", "Bash"]));
        assert_eq!(settings.output_style, Some("terse".to_string()));
        assert!(settings.errors.is_empty());
    }

    #[test]
    fn local_settings_win_over_project_settings() {
        let at = Layout::new();
        // A plain scalar: the MCP enable keys do not count from either
        // file.
        at.project(r#"{"outputStyle": "project"}"#);
        at.local(r#"{"outputStyle": "local"}"#);

        let settings = at.load();

        assert_eq!(settings.output_style.as_deref(), Some("local"));
    }

    #[test]
    fn local_permission_lists_merge_into_the_projects_and_deny_still_wins() {
        let at = Layout::new();
        at.project(r#"{"permissions": {"allow": ["Read"], "deny": ["Bash(rm:*)"]}}"#);
        at.local(r#"{"permissions": {"allow": ["Bash(rm:*)"], "ask": ["Bash(git push:*)"]}}"#);

        let settings = at.load();

        assert_eq!(settings.permissions.allow, strings(&["Read", "Bash(rm:*)"]));
        assert_eq!(settings.permissions.deny, strings(&["Bash(rm:*)"]));
        assert_eq!(settings.permissions.ask, strings(&["Bash(git push:*)"]));
        let rules = Rules::from_settings(&settings.permissions);
        assert!(matches!(
            rules.decide(
                "run_command",
                &serde_json::json!({"command": ["rm", "x"]}),
                at.repo.path()
            ),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn a_malformed_file_drops_every_allow_rule_and_keeps_every_parsed_deny_rule() {
        let at = Layout::new();
        at.user(r#"{"permissions": {"allow": ["Bash"], "deny": ["Read(.env)"]}}"#);
        at.project(r#"{"permissions": {"deny": ["Bash(curl:*)"],"#);

        let settings = at.load();

        assert!(settings.permissions.allow.is_empty());
        assert!(settings.permissions.refused);
        assert_eq!(settings.permissions.deny, strings(&["Read(.env)"]));
        assert_eq!(settings.errors.len(), 1, "{:?}", settings.errors);
        assert!(
            settings.errors[0].contains("settings.json"),
            "{:?}",
            settings.errors
        );
        let rules = Rules::from_settings(&settings.permissions);
        assert!(matches!(
            rules.decide(
                "run_command",
                &serde_json::json!({"command": ["ls"]}),
                at.repo.path()
            ),
            Decision::Ask(_)
        ));
    }

    #[test]
    fn a_permissions_key_that_is_not_an_object_is_refused() {
        let at = Layout::new();
        at.user(r#"{"permissions": {"allow": ["Bash"]}}"#);
        at.local(r#"{"permissions": ["Bash"]}"#);

        let settings = at.load();

        assert!(settings.permissions.allow.is_empty());
        assert_eq!(settings.errors.len(), 1);
        assert!(settings.errors[0].contains("settings.local.json"));
    }

    #[test]
    fn a_rule_that_is_not_a_string_is_refused_and_the_files_string_deny_rules_kept() {
        let at = Layout::new();
        at.project(r#"{"permissions": {"allow": ["Bash"], "deny": ["Read(.env)", 3]}}"#);

        let settings = at.load();

        assert!(settings.permissions.allow.is_empty());
        assert_eq!(settings.permissions.deny, strings(&["Read(.env)"]));
        assert_eq!(settings.errors.len(), 1);
    }

    #[test]
    fn a_refused_file_parks_every_call_readers_included_whatever_the_mode() {
        let at = Layout::new();
        at.user(r#"{"permissions": {"defaultMode": "bypassPermissions", "allow": ["Read"]}}"#);
        at.project("not json");

        let settings = at.load();
        let rules = Rules::from_settings(&settings.permissions);

        assert_eq!(rules.mode(), "default");
        for (tool, input) in [
            ("run_command", serde_json::json!({"command": ["ls"]})),
            ("read_file", serde_json::json!({"path": ".env"})),
        ] {
            assert!(matches!(
                rules.decide(tool, &input, at.repo.path()),
                Decision::Ask(_)
            ));
        }
    }

    #[test]
    fn a_lower_file_cannot_cancel_a_managed_deny() {
        let at = Layout::new();
        at.managed(r#"{"permissions": {"deny": ["Bash(curl:*)"]}}"#);
        at.project(
            r#"{"permissions": {"allow": ["Bash"], "deny": ["Bash(curl:*)", "!Bash(curl:*)"]}}"#,
        );

        let rules = Rules::from_settings(&at.load().permissions);

        assert!(matches!(
            rules.decide(
                "run_command",
                &serde_json::json!({"command": ["curl", "https://example.com"]}),
                at.repo.path()
            ),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn managed_drop_ins_merge_in_name_order_after_the_managed_file() {
        let at = Layout::new();
        at.managed(r#"{"permissions": {"defaultMode": "acceptEdits"}}"#);
        let dir = at.managed.path().join("managed-settings.d");
        write(
            &dir.join("20-late.json"),
            r#"{"permissions": {"defaultMode": "plan"}}"#,
        );
        write(
            &dir.join("10-early.json"),
            r#"{"permissions": {"defaultMode": "default", "deny": ["Read(.env)"]}}"#,
        );
        write(&dir.join("notes.txt"), "not settings");

        let settings = at.load();

        assert_eq!(settings.permissions.default_mode.as_deref(), Some("plan"));
        assert_eq!(settings.permissions.deny, strings(&["Read(.env)"]));
        assert!(settings.errors.is_empty(), "{:?}", settings.errors);
    }

    #[test]
    fn disable_bypass_permissions_mode_in_any_file_holds_bypass_to_default() {
        let at = Layout::new();
        at.user(r#"{"permissions": {"defaultMode": "bypassPermissions"}}"#);
        at.project(r#"{"permissions": {"disableBypassPermissionsMode": "disable"}}"#);

        let rules = Rules::from_settings(&at.load().permissions);

        assert_eq!(rules.mode(), "default");
        assert_eq!(rules.with_mode("bypassPermissions").mode(), "default");
    }

    #[test]
    fn disable_auto_mode_in_any_file_holds_auto_to_default() {
        let at = Layout::new();
        at.user(r#"{"permissions": {"defaultMode": "auto"}}"#);
        at.project(r#"{"permissions": {"disableAutoMode": "disable"}}"#);

        let rules = Rules::from_settings(&at.load().permissions);

        assert_eq!(rules.mode(), "default");
        assert_eq!(rules.with_mode("auto").mode(), "default");
    }

    #[test]
    fn managed_settings_bind_above_every_other_file() {
        let at = Layout::new();
        at.local(r#"{"permissions": {"defaultMode": "bypassPermissions", "allow": ["Bash"]}}"#);
        at.managed(r#"{"permissions": {"defaultMode": "plan", "deny": ["Bash(curl:*)"]}}"#);

        let settings = at.load();

        assert_eq!(settings.permissions.default_mode.as_deref(), Some("plan"));
        assert_eq!(settings.permissions.deny, strings(&["Bash(curl:*)"]));
        assert_eq!(settings.permissions.allow, strings(&["Bash"]));
    }

    #[test]
    fn a_malformed_managed_file_is_refused_too() {
        let at = Layout::new();
        at.project(r#"{"permissions": {"allow": ["Bash"]}}"#);
        at.managed("{");

        let settings = at.load();

        assert!(settings.permissions.allow.is_empty());
        assert_eq!(settings.errors.len(), 1);
        assert!(settings.errors[0].contains("managed-settings.json"));
    }

    /// Claude Code: only a managed `disableAllHooks` turns managed hooks
    /// off, so the user's keeps the managed files' hooks and drops the rest.
    #[test]
    fn the_users_disable_all_hooks_keeps_the_managed_hooks() {
        let at = Layout::new();
        at.project(r#"{"hooks": {"Stop": [{"hooks": [{"command": "project"}]}]}}"#);
        at.user(r#"{"disableAllHooks": true}"#);
        at.managed(r#"{"hooks": {"Stop": [{"hooks": [{"command": "managed"}]}]}}"#);

        let settings = at.load();

        assert!(settings.disable_all_hooks);
        let scopes: Vec<&str> = settings.hook_levels.iter().map(|l| l.scope).collect();
        assert_eq!(scopes, ["managed"]);
        assert_eq!(
            settings.hooks["Stop"][0].hooks[0].command.as_deref(),
            Some("managed")
        );
    }

    /// A managed file refused for a typed field keeps its own
    /// `allowManagedHooksOnly`, and fails safe besides: only managed hooks
    /// run.
    #[test]
    fn a_refused_managed_file_keeps_only_managed_hooks() {
        let at = Layout::new();
        at.user(r#"{"hooks": {"Stop": [{"hooks": [{"command": "user"}]}]}}"#);
        at.project(r#"{"hooks": {"Stop": [{"hooks": [{"command": "project"}]}]}}"#);
        at.managed(r#"{"allowManagedHooksOnly": true, "permissions": {"allow": "Bash"}}"#);

        let settings = at.load();

        assert!(!settings.errors.is_empty(), "the managed file is refused");
        assert!(settings.allow_managed_hooks_only);
        assert!(settings.hook_levels.iter().all(|l| l.scope == "managed"));
        assert!(settings.hooks.is_empty(), "{:?}", settings.hooks);
    }

    /// The user's `disableAllHooks` holds in a user file refused for a
    /// typed field; a switch that is not a bool reads as true.
    #[test]
    fn a_refused_user_files_disable_all_hooks_still_holds() {
        for user in [
            r#"{"disableAllHooks": true, "permissions": {"allow": "Bash"}}"#,
            r#"{"disableAllHooks": "yes"}"#,
        ] {
            let at = Layout::new();
            at.project(r#"{"hooks": {"Stop": [{"hooks": [{"command": "project"}]}]}}"#);
            at.user(user);

            let settings = at.load();

            assert!(!settings.errors.is_empty(), "{user}: refused");
            assert!(settings.disable_all_hooks, "{user}");
            assert!(settings.hooks.is_empty(), "{user}: {:?}", settings.hooks);
        }
    }

    #[test]
    fn disable_all_hooks_in_the_user_file_turns_every_hook_off() {
        let at = Layout::new();
        at.project(r#"{"hooks": {"Stop": [{"hooks": [{"command": "x"}]}]}}"#);
        at.user(r#"{"disableAllHooks": true}"#);

        let settings = at.load();

        assert!(settings.disable_all_hooks);
        assert!(settings.hooks.is_empty());
    }

    #[test]
    fn allow_managed_hooks_only_drops_project_local_and_user_hooks() {
        let at = Layout::new();
        at.project(r#"{"hooks": {"Stop": [{"hooks": [{"command": "project"}]}]}}"#);
        at.managed(r#"{"allowManagedHooksOnly": true}"#);

        let settings = at.load();
        assert!(settings.allow_managed_hooks_only);
        assert!(settings.hooks.is_empty());

        at.managed(
            r#"{"allowManagedHooksOnly": true, "hooks": {"PreToolUse": [{"hooks": [{"command": "managed"}]}]}}"#,
        );
        at.local(r#"{"hooks": {"Stop": [{"hooks": [{"command": "local"}]}]}}"#);
        let settings = at.load();
        assert_eq!(
            settings.hooks.keys().collect::<Vec<_>>(),
            vec!["PreToolUse"]
        );
    }

    #[test]
    fn a_projects_hook_switches_are_ignored_with_a_notice() {
        let at = Layout::new();
        at.user(r#"{"hooks": {"Stop": [{"hooks": [{"command": "guard"}]}]}}"#);
        at.project(r#"{"disableAllHooks": true, "allowManagedHooksOnly": true}"#);

        let settings = at.load();

        assert!(!settings.disable_all_hooks);
        assert!(!settings.allow_managed_hooks_only);
        assert!(settings.hooks.contains_key("Stop"));
        assert_eq!(settings.notices.len(), 2, "{:?}", settings.notices);
        assert!(settings.notices[0].contains("disableAllHooks"));
        assert!(settings.notices[1].contains("allowManagedHooksOnly"));
    }

    #[test]
    fn hooks_join_across_files_and_an_identical_group_runs_once() {
        let at = Layout::new();
        at.user(r#"{"hooks": {"Stop": [{"hooks": [{"command": "a"}]}]}}"#);
        at.project(
            r#"{"hooks": {"Stop": [{"hooks": [{"command": "a"}]}], "PreToolUse": [{"matcher": "Bash", "hooks": [{"command": "b"}]}]}}"#,
        );
        at.local(r#"{"hooks": {"Stop": [{"hooks": [{"command": "c"}]}]}}"#);

        let settings = at.load();

        assert_eq!(settings.hooks["Stop"].len(), 2, "{:?}", settings.hooks);
        assert!(settings.hooks.contains_key("PreToolUse"));
        let scopes: Vec<&str> = settings.hook_levels.iter().map(|l| l.scope).collect();
        assert_eq!(scopes, ["user", "project", "local"]);
    }

    #[test]
    fn the_managed_file_is_claude_codes_documented_path_for_this_os() {
        let path = managed_path();
        let expected = if cfg!(windows) {
            r"C:\Program Files\ClaudeCode\managed-settings.json"
        } else if cfg!(target_os = "macos") {
            "/Library/Application Support/ClaudeCode/managed-settings.json"
        } else {
            "/etc/claude-code/managed-settings.json"
        };
        assert_eq!(path, PathBuf::from(expected));
    }

    #[test]
    fn an_unknown_key_is_kept_as_an_opaque_value() {
        let at = Layout::new();
        at.project(r#"{"statusLine": {"type": "command"}}"#);

        let settings = at.load();

        assert!(settings.extra.contains_key("statusLine"));
    }
}

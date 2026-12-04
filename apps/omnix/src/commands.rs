//! The five commands `main.rs` dispatches to. Each returns the process exit
//! code it wants (0 ok, 1 error, 2 budget or no candidate) rather than an
//! `anyhow::Error` for the expected "no candidate" case, so that case never
//! prints as a backtrace-shaped failure.

use std::collections::{BTreeMap, HashSet};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use omnix::conventions::hooks::Runner;
use omnix::conventions::instructions::{self, Nested};
use omnix::conventions::permissions::Rules;
use omnix::conventions::{Governed, settings};
use omnix::model::{
    Block, Message, Request, Role, StreamEvent, ToolHandler, ToolOutcome, ToolSpec,
};
use omnix::providers::Provider;
use omnix::router::{Budget, Outcome, Router};
use omnix::run::{self, Limits, RunLog, RunStatus};
use omnix::tools::LocalTools;
use serde_json::{Value, json};

use crate::config::Config;
use crate::scores::{Scores, for_router};
use crate::{ids, probe, registry};

/// `omnix run --tools`'s gate: every call goes through `governed` (the
/// workspace's permission rules and hooks, as `claude -p` runs them), and a
/// call it would park on asks at the terminal instead: `y` allows once, `a`
/// allows that tool for the rest of this process's run (there is no session
/// to persist a decision into, unlike the server), anything else denies. A
/// hook's `ask` or an ask rule prompts every time, past an `a`, as Claude
/// Code keeps them above a session allow. An allowed call runs on the input
/// the gate parked on (a PreToolUse hook's `updatedInput` applied) through
/// `Governed::run_allowed`, as the server runs a decided call (`turn.rs`'s
/// `resume_turn`). `allowed` holds the `a` answers; it is a `Mutex` because
/// `ToolHandler` requires `Send + Sync`. The run loop calls parallel safe
/// tools (readers) on concurrent threads, and an ask rule or hook can park
/// a reader, so each prompt, from its lines through the answer and the
/// `allowed` update, runs under `allowed`'s lock: one prompt at a time, each
/// naming its call's input so the operator knows which call is answered.
struct TerminalTools<'a, H: ToolHandler> {
    governed: &'a Governed<H>,
    allowed: Mutex<HashSet<String>>,
    /// The run's sandbox: an escalation it would not take
    /// is refused before the prompt.
    sandbox: omnix::tools::run_command::PolicySource,
}

/// `s` safe to print: a control character (a tab aside), a bidi override or
/// mark, a zero-width character or a line or paragraph separator is
/// escaped, so a model-written value cannot return the cursor, erase,
/// conceal or hide a line, or reorder text to pass for another call's
/// prompt.
fn clean(s: &str) -> String {
    s.chars()
        .map(|c| {
            let hidden = matches!(
                c,
                '\u{061c}'
                    | '\u{200b}'..='\u{200f}'
                    | '\u{2028}'..='\u{202e}'
                    | '\u{2060}'..='\u{2069}'
                    | '\u{feff}'
            );
            if (c.is_control() && c != '\t') || hidden {
                c.escape_default().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

/// Whether `s` is a block of more than one line; `x\n` is one line, whose
/// newline `clean` escapes.
fn several_lines(s: &str) -> bool {
    s.lines().nth(1).is_some()
}

/// `input` on one line: an object's fields as `key: value` with strings
/// unquoted, a string of several lines as its line count (`prompt` shows
/// it whole), anything else as JSON. Keys and values are all cleaned:
/// serde_json escapes only C0 controls, so an array element could still
/// carry a bidi override or a C1 control.
fn fields(input: &Value) -> String {
    match input.as_object() {
        Some(map) => map
            .iter()
            .map(|(k, v)| {
                let k = clean(k);
                match v.as_str() {
                    Some(s) if several_lines(s) => format!("{k}: <{} lines>", s.lines().count()),
                    Some(s) => format!("{k}: {}", clean(s)),
                    None => format!("{k}: {}", clean(&v.to_string())),
                }
            })
            .collect::<Vec<_>>()
            .join(", "),
        None => clean(&input.to_string()),
    }
}

/// The permission prompt for a parked call: each string field of several
/// lines (a patch) printed once, line by line and cleaned, then the
/// question naming the call's one-line `fields`. The name, each key and
/// each value go through `clean`.
fn prompt(name: &str, input: &Value, rewritten: bool, once: bool) -> String {
    let mut out = String::new();
    // An escalation is headed with its mode and the model's
    // reason, and asked about each time, never for the whole run.
    let escalating = omnix::tools::sandbox::escalates(name, input);
    if escalating {
        let field = |k: &str| clean(input[k].as_str().unwrap_or_default());
        out.push_str(&format!(
            "`{}` asks to run outside the sandbox, under {}: {}\n",
            clean(name),
            field("sandbox"),
            field("justification"),
        ));
    }
    for (k, v) in input.as_object().into_iter().flatten() {
        if let Some(s) = v.as_str().filter(|s| several_lines(s)) {
            out.push_str(&format!("{}:\n", clean(k)));
            for line in s.lines() {
                out.push_str(&format!("  {}\n", clean(line)));
            }
        }
    }
    let by_hook = if rewritten {
        ", as a hook changed it"
    } else {
        ""
    };
    let choices = if escalating || once {
        "[y]es once, anything else denies"
    } else {
        "[y]es once, [a]llow for this run, anything else denies"
    };
    out.push_str(&format!(
        "allow `{}` ({}){by_hook}? {choices}: ",
        clean(name),
        fields(input)
    ));
    out
}

impl<H: ToolHandler> ToolHandler for TerminalTools<'_, H> {
    fn specs(&self) -> Vec<ToolSpec> {
        self.governed.specs()
    }

    fn call(&self, name: &str, args: &Value) -> ToolOutcome {
        eprintln!("tool: {} {}", clean(name), fields(args));
        if omnix::tools::sandbox::escalates(name, args) {
            let policy = (self.sandbox)();
            if let Err(reason) =
                omnix::tools::sandbox::escalation(args, policy.mode, !policy.deny_read.is_empty())
            {
                return ToolOutcome::Denied(reason);
            }
        }
        let outcome = self.governed.call(name, args);
        let parked = omnix::model::take_parked();
        if !matches!(outcome, ToolOutcome::Proposed(_)) {
            return outcome;
        }
        let forced = parked.as_ref().is_some_and(|p| p.forced);
        // A mod's `decider: "person"` ask is a person's to answer: asked at
        // a terminal as any park is, and refused with the mod's reason,
        // unasked, when stdin is no terminal (a script, a pipe).
        let asked_by_mod = parked.as_ref().and_then(|p| p.person.clone());
        let terminal = std::io::stdin().is_terminal();
        let person = asked_by_mod.clone().filter(|_| !terminal);
        let input = parked.map_or_else(|| args.clone(), |p| p.input);
        let mut allowed = self.allowed.lock().unwrap_or_else(|p| p.into_inner());
        if person.is_some() || forced || !allowed.contains(name) {
            let mut line = String::new();
            if person.is_none() {
                if let Some(reason) = &asked_by_mod {
                    eprintln!("a mod asks you to decide this call: {}", clean(reason));
                }
                let once = asked_by_mod.is_some();
                eprint!("{}", prompt(name, &input, &input != args, once));
                let _ = std::io::stderr().flush();
                if std::io::stdin().read_line(&mut line).is_err() {
                    return ToolOutcome::Denied(
                        "could not read a decision from the terminal".into(),
                    );
                }
            }
            let escalating = omnix::tools::sandbox::escalates(name, &input);
            match line.trim() {
                "y" | "Y" => {}
                // A person ask is answered for this call alone.
                "a" | "A" if asked_by_mod.is_some() => {}
                "a" | "A" if !escalating => {
                    allowed.insert(name.to_string());
                }
                _ => {
                    // The person's No is Claude Code's
                    // PermissionDenied, as on a server's approval card.
                    let reason = person.unwrap_or_else(|| "denied by the operator".to_string());
                    let Some(hooks) = self.governed.hooks() else {
                        return ToolOutcome::Denied(reason);
                    };
                    let site = omnix::model::call_site();
                    return ToolOutcome::Denied(omnix::conventions::permission_denied(
                        hooks,
                        hooks.project_dir(),
                        name,
                        &input,
                        site.as_ref().map(|s| s.id.as_str()),
                        reason,
                    ));
                }
            }
        } else if &input != args {
            eprintln!("a hook changed it to: {} {}", clean(name), fields(&input));
        }
        drop(allowed);
        self.governed.run_allowed(name, &input)
    }

    fn reminders(&self) -> Vec<String> {
        self.governed.reminders()
    }

    /// Claude Code's PostCompact once the loop compacted
    /// (`conventions::post_compact`, as the server's turns fire it), then what
    /// the stack adds after a compaction.
    fn compacted(&self) -> Vec<String> {
        if let Some(hooks) = self.governed.hooks() {
            omnix::conventions::post_compact(hooks, "auto");
        }
        self.governed.compacted()
    }

    fn hooks(&self) -> Option<&Runner> {
        self.governed.hooks()
    }
}

/// The sandbox an `omnix run --tools` run's own tools work under:
/// `OMNIX_SANDBOX`, else the settings for `cwd` read at each call and held to
/// the narrowest mode they named during the run.
fn run_sandbox(
    home: &Path,
    run_id: &str,
    cwd: &Path,
    user_home: &Path,
) -> omnix::tools::run_command::PolicySource {
    use omnix::tools::sandbox::{self, Floor, Policy};
    let floor = Mutex::new(Floor::default());
    let (home, run_id, cwd, user_home) = (
        home.to_path_buf(),
        run_id.to_string(),
        cwd.to_path_buf(),
        user_home.to_path_buf(),
    );
    Arc::new(move || {
        let settings = sandbox::resolve(&cwd, &user_home);
        let mode = sandbox::env_mode().unwrap_or_else(|| {
            floor
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .apply_settings(&settings)
        });
        Policy {
            mode,
            root: cwd.clone(),
            temp: home.join("runs").join(&run_id).join("tmp"),
            deny_read: settings.deny_read,
            hidden: vec![
                home.join(crate::serve::BOOT_FILE),
                home.join(omnix::tools::sandbox::DESKTOP_HANDOFF_FILE),
                std::env::temp_dir().join("omnix-mcp"),
            ],
            omnix_home: Some(home.clone()),
        }
    })
}

/// What `claude -p` puts in front of the model before `prompt`, for a run
/// in `cwd`: the CLAUDE.md files and auto memory
/// (`instructions::load`) opening the system prompt, `system` after them,
/// and the SessionStart (`startup`) and UserPromptSubmit hooks' context as
/// `<system-reminder>` blocks after the prompt. When every candidate is
/// `claude_code`, its CLI loads the files and runs those hooks itself: the
/// provider is told what it loads (`turn.rs`'s `configure_claude_code`)
/// and no hook runs here. `hooks` is the run's one runner, which
/// `--tools` then hands to `Governed`. `Err` is a blocked prompt's hook
/// line. Hook lines for the user go to stderr.
#[allow(clippy::too_many_arguments)]
fn workspace_turn(
    hooks: &Runner,
    run_id: &str,
    cwd: &Path,
    router: &Router,
    providers: &BTreeMap<String, Box<dyn Provider>>,
    capability: &str,
    system: Option<String>,
    prompt: String,
) -> std::result::Result<(String, Vec<Block>, instructions::Instructions), String> {
    let user_home = crate::turn::user_home();
    let loaded = instructions::load(cwd, &user_home);
    crate::turn::configure_claude_code(
        providers,
        run_id,
        cwd,
        &user_home,
        None,
        &loaded,
        &[],
        &None,
    );
    let system = [loaded.text.clone(), system.unwrap_or_default()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    // `session.start`, then `prompt.submit`, which may rewrite
    // the prompt or drop it (the run then prints why and exits 1).
    #[cfg(feature = "mods")]
    let (prompt, mod_context) = match hooks.mods() {
        Some(link) => {
            link.host.session_start(&link.scope, "terminal", false);
            link.host
                .prompt_submit(&link.scope, &prompt, None)
                .map_err(|reason| format!("Dropped by a mod's prompt.submit hook: {reason}"))?
        }
        None => (prompt, Vec::new()),
    };
    let mut content = Vec::new();
    #[cfg(feature = "mods")]
    content.extend(mod_context.iter().map(|c| Block::Text {
        text: omnix::conventions::system_reminder(&format!(
            "prompt.submit hook additional context: {c}"
        )),
    }));
    if !crate::turn::cli_only(router, providers, capability, None, None, None) {
        let context = crate::turn::prompt_hooks(hooks, cwd, &prompt, Some("startup"));
        for line in hooks.take_notices() {
            eprintln!("{line}");
        }
        content.extend(context?.iter().map(|c| Block::Text {
            text: omnix::conventions::system_reminder(c),
        }));
    }
    content.insert(0, Block::Text { text: prompt });
    Ok((system, content, loaded))
}

/// `turn.start` and `turn.complete` for the one turn `omnix run` makes,
/// through the same host calls a server turn makes.
#[cfg(feature = "mods")]
struct ModsTurn {
    id: String,
    started: std::time::Instant,
}

#[cfg(feature = "mods")]
impl ModsTurn {
    fn start(hooks: &Runner, id: &str, messages: &[Message]) -> ModsTurn {
        // The prompt as `prompt.submit` left it, the request's first block.
        let text = messages
            .first()
            .and_then(|m| m.content.first())
            .and_then(|b| match b {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .unwrap_or_default();
        if let Some(link) = hooks.mods() {
            link.host.turn_start(&link.scope, text, id);
        }
        ModsTurn {
            id: id.to_string(),
            started: std::time::Instant::now(),
        }
    }

    /// Prints a hook's differing text under the answer, as a notice line.
    fn complete(&self, hooks: &Runner, answer: &str, reason: &str, usage: Option<Value>) {
        let Some(link) = hooks.mods() else {
            return;
        };
        let mut e = json!({
            "answer": answer,
            "durationMs": self.started.elapsed().as_millis() as u64,
            "isAborted": false,
            "turnId": self.id,
            "reason": reason,
        });
        if let Some(usage) = usage {
            e["usage"] = usage;
        }
        if let Some(text) = link.host.turn_complete(&link.scope, e) {
            eprintln!("{text}");
        }
    }
}

/// Starts this run's mods (`docs/omnix.md` 4.18): the `--mod-dir` folders
/// and `OMNIX_MOD_DIRS`, then the user's under `<home>/mods`, with no hot
/// reload (the run is one request); each line goes to stderr. `None` when
/// there is no mod to load.
#[cfg(feature = "mods")]
fn start_mods(home: &Path, mut dirs: Vec<PathBuf>) -> Option<std::sync::Arc<omnix::mods::Host>> {
    dirs.extend(omnix::mods::env_mod_dirs());
    let cwd = std::env::current_dir()
        .ok()
        .map(|c| omnix::mods::plain_canonical(&c));
    let project = cwd.as_deref().and_then(omnix::mods::project_mods);
    if dirs.is_empty() && !home.join("mods").is_dir() && project.is_none() {
        return None;
    }
    let mut config = omnix::mods::Config::new(dirs, Some(home.to_path_buf()));
    config.reload = false;
    let host = omnix::mods::Host::start(config);
    omnix::mods::install(home, host.clone());
    // A headless run never loads a project mod the user has not trusted
    // (`OMNIX_TRUST_ALL` trusts every one).
    if let (Some(cwd), Some(project)) = (cwd, project) {
        if omnix::conventions::hooks::is_mods_trusted(home, &project.root, &project.hash) {
            host.load_project(&cwd);
        } else {
            eprintln!(
                "omnix: the project mods in {} are not trusted, so they did not load; trust them with `omnix mods trust {}` or in the app",
                project.root, project.root
            );
        }
    }
    Some(host)
}

/// `omnix mods validate <dir>`: the report, or one JSON object with
/// `--json`; exit 1 when the load would refuse anything. With no refusal
/// it lays the declarations a load lays (`mods::types::write`, a root
/// `tsconfig.json` too when the mod has none), so `tsc -p <dir>` checks a
/// mod no session has loaded yet: Omnix's own addition, as Claude Code's
/// validate only reads.
#[cfg(feature = "mods")]
pub fn mods_validate(dir: &Path, as_json: bool) -> Result<i32> {
    // Absolute first: a relative `.` reads as an empty root, outside which
    // the mod's own files would seem to lie.
    let dir = &omnix::mods::plain_canonical(dir);
    let analysis = omnix::mods::validate::analyze(dir);
    if let Some(manifest) = analysis
        .manifest
        .as_ref()
        .filter(|_| analysis.refusals.is_empty())
    {
        omnix::mods::types::write(dir, manifest);
    }
    if as_json {
        println!("{}", analysis.json());
    } else {
        print!("{}", analysis.text());
    }
    Ok(if analysis.refusals.is_empty() { 0 } else { 1 })
}

/// `omnix mods trust [<folder>]`: trusts the project mods of `folder` (the
/// current one by default) at their present hash, as the app's trust card
/// does, writing `mods_hash` into `<home>/trust.json`; a later change to any
/// file a module can load revokes it.
#[cfg(feature = "mods")]
pub fn mods_trust(home: &Path, folder: Option<PathBuf>) -> Result<i32> {
    let folder = match folder {
        Some(f) => f,
        None => std::env::current_dir()?,
    };
    // The folder as `omnix run` names it (`plain_canonical`), so `..` or a
    // relative path writes the key a run matches.
    let folder = omnix::mods::plain_canonical(&folder);
    let Some(project) = omnix::mods::project_mods(&folder) else {
        eprintln!(
            "omnix: {} has no project mods (.claude/mods/<name>/)",
            folder.display()
        );
        return Ok(1);
    };
    omnix::conventions::hooks::set_mods_trust(home, &project.root, &project.hash, true)?;
    let names: Vec<&str> = project
        .mods
        .iter()
        .filter_map(|m| m["name"].as_str())
        .collect();
    println!(
        "trusted the project mods in {} ({}) at {}",
        project.root,
        names.join(", "),
        &project.hash[..12]
    );
    Ok(0)
}

/// `omnix mods test <dir>`: every `*.test.ts` of the mod on the mods
/// runtime, one line per test; exit 1 when one fails or the mod does not
/// load.
#[cfg(feature = "mods")]
pub fn mods_test(dir: &Path) -> Result<i32> {
    match omnix::mods::test::run(dir) {
        Ok(outcomes) => {
            let (text, ok) = omnix::mods::test::report(&outcomes);
            print!("{text}");
            Ok(if ok { 0 } else { 1 })
        }
        Err(reason) => {
            eprintln!("{}: did not load: {reason}", dir.display());
            Ok(1)
        }
    }
}

/// A fresh binary with neither `config.toml` nor a stored key gives no
/// signal that anything is missing until a command fails on a network
/// error; a next step fits in one screen,
/// the way `claude` and `codex` name their own setup on a bare first run.
/// This fires on `main`'s way into any command including the bare TUI
/// launch, but not on a line that asks only for the version or for help,
/// and never again once either a config file or a key exists, so a
/// configured user never sees it (docs/omnix.md 1b, the "Install" row).
pub fn print_first_run_hint_if_needed(home: &Path) {
    if home.join("config.toml").exists() {
        return;
    }
    let has_key = |provider: &str| crate::keys::resolve(provider).ok().flatten().is_some();
    if has_key("anthropic") || has_key("openai") || has_key("deepseek") {
        return;
    }
    eprintln!("omnix has no provider set up yet.");
    eprintln!("run `omnix setup anthropic` (or openai, deepseek, or local) to add one.");
    eprintln!("run `omnix doctor` any time to see what is missing.");
}

pub fn setup(
    home: &Path,
    provider: &str,
    key: Option<String>,
    base_url: Option<String>,
) -> Result<i32> {
    let mut cfg = Config::load(home)?;
    if let Some(url) = base_url {
        set_base_url(&mut cfg, provider, url)?;
    }

    // `local` usually runs with no key at all; only anthropic and openai
    // always need one, so local is prompted only when `--key` was actually
    // passed, never blocked on an empty terminal paste.
    let mut said = String::new();
    if provider != "local" || key.is_some() {
        let value = match key {
            Some(k) => k,
            None => {
                eprintln!("no rpassword dependency in this app; the key you paste is not hidden");
                eprint!("{provider} API key: ");
                let mut line = String::new();
                std::io::stdin()
                    .read_line(&mut line)
                    .context("read key from stdin")?;
                line.trim().to_string()
            }
        };
        if !value.is_empty() {
            crate::keys::store(provider, &value)?;
            said.push_str("key stored; ");
        }
    }

    cfg.save(home)?;

    // A local server's own list is the `local` catalog, and the probe asks
    // with a model from it.
    let mut listed = Vec::new();
    if provider == "local"
        && let Some(ids) = probe::fetch_local_models(&cfg.providers.local.base_url)
    {
        probe::cache_local_models(home, &ids).context("write local-models.json")?;
        if ids.is_empty() {
            println!(
                "omnix setup local: the server lists no models; pull one on it, then run this again"
            );
            return Ok(0);
        }
        let noun = if ids.len() == 1 { "model" } else { "models" };
        said.push_str(&format!("{} {noun} listed; ", ids.len()));
        listed = ids;
    }
    // The probe runs a subscription CLI when `provider` names one.
    let providers = providers_killed_on_exit(&cfg)?;
    let reachable = match (
        providers.get(provider),
        probe::cheapest_model(provider, &cfg, &listed),
    ) {
        (Some(p), Some(model)) => probe::probe(p.as_ref(), &model),
        _ => false,
    };
    println!(
        "omnix setup {provider}: {said}endpoint {}",
        if reachable {
            "reachable"
        } else {
            "not reachable (check the key and base url)"
        }
    );
    Ok(0)
}

/// `--base-url` for an API provider: its `[providers.<id>] base_url`.
fn set_base_url(cfg: &mut Config, provider: &str, url: String) -> Result<()> {
    match provider {
        "anthropic" => cfg.providers.anthropic.base_url = url,
        "openai" => cfg.providers.openai.base_url = url,
        "deepseek" => cfg.providers.deepseek.base_url = url,
        "local" => cfg.providers.local.base_url = url,
        other => anyhow::bail!("unknown provider `{other}`"),
    }
    Ok(())
}

/// `omnix setup dictation --engine whisper_server --url <endpoint>` (or
/// `--engine openai`, `--engine none`): writes `[dictation]` and nothing
/// else, no key prompt, since `openai` reuses the same `openai_api_key`
/// entry `setup openai` already writes (`docs/omnix.md` 4.13). `--download`
/// additionally fetches the pinned whisper.cpp sidecar and model
/// (`omnix::dictation::sidecar::install`); it is the one network fetch this
/// command ever makes, and only when a user passes the flag, never on a
/// bare `setup dictation`. `--gpu` (`--download` only) fetches the CUDA
/// build instead of the CPU build, and `--model` picks which of
/// `tiny.en`/`base.en`/`small.en` to fetch alongside it (`tiny.en` when
/// omitted).
pub fn setup_dictation(
    home: &Path,
    engine: Option<String>,
    url: Option<String>,
    download: bool,
    gpu: bool,
    model: Option<String>,
) -> Result<i32> {
    let engine = engine.unwrap_or_else(|| "none".to_string());
    let installed = apply_dictation(home, &engine, url, download, gpu, model, true)?;
    if let Some(report) = installed {
        println!("{report}");
    }
    Ok(0)
}

/// `setup dictation`'s work, shared with `POST /setup/dictation`: checks
/// the engine and the model before anything is written, writes
/// `[dictation]`, then with `download` installs the sidecar and returns its
/// report line. `announce` prints the two lines the terminal shows.
pub fn apply_dictation(
    home: &Path,
    engine: &str,
    url: Option<String>,
    download: bool,
    gpu: bool,
    model: Option<String>,
    announce: bool,
) -> Result<Option<String>> {
    if !["whisper_server", "openai", "none"].contains(&engine) {
        anyhow::bail!("unknown dictation engine `{engine}` (whisper_server, openai, none)");
    }
    let model = match model {
        Some(m) => omnix::dictation::sidecar::Model::parse(&m)?,
        None => omnix::dictation::sidecar::Model::default(),
    };
    let mut cfg = Config::load(home)?;
    cfg.dictation.engine = engine.to_string();
    cfg.dictation.url = url;
    cfg.save(home)?;
    if announce {
        println!("omnix setup dictation: engine {engine}");
    }
    if !download {
        return Ok(None);
    }
    let build = if gpu {
        omnix::dictation::sidecar::Build::Cuda
    } else {
        omnix::dictation::sidecar::Build::Cpu
    };
    if announce {
        let paths = omnix::dictation::sidecar::Paths::new(home);
        omnix::dictation::sidecar::announce_download(&paths, build, model);
    }
    omnix::dictation::sidecar::install(home, build, model).map(Some)
}

/// `omnix setup computer [--enable] [--app "<title>=<tier>"]...`
/// (`docs/omnix.md` 4.16): writes `[computer]`, nothing else. `--enable`
/// turns the tool on; repeating `--app` adds one window-title-substring to
/// tier mapping per flag, tier one of `view`, `click`, `full`, and never
/// removes an app already configured, so a second `setup computer --app`
/// call only adds or overwrites entries by name. With neither flag, prints
/// the current section unchanged (the read-only form `omnix doctor`'s row
/// also shows).
pub fn setup_computer(home: &Path, enable: bool, apps: Vec<String>) -> Result<i32> {
    let mut cfg = Config::load(home)?;
    if enable {
        cfg.computer.enabled = true;
    }
    for spec in &apps {
        let Some((title, tier)) = spec.split_once('=') else {
            anyhow::bail!("`--app` needs `<title>=<tier>`, got `{spec}`");
        };
        if omnix::tools::computer::Tier::parse(tier).is_none() {
            anyhow::bail!("unknown computer tier `{tier}` (view, click, full)");
        }
        cfg.computer
            .apps
            .insert(title.to_string(), tier.to_string());
    }
    cfg.save(home)?;
    println!(
        "omnix setup computer: enabled {}, {} app(s) configured",
        cfg.computer.enabled,
        cfg.computer.apps.len()
    );
    Ok(0)
}

/// Runs `<binary> --version` with a 10s leash; `Some(trimmed stdout)` on a
/// zero exit, `None` on anything else (missing binary, non-zero exit,
/// timeout). Used by both subscription setup verbs below and by
/// `setup_bare`'s own detection, so a hung `.cmd` shim can never block
/// `omnix setup` or `omnix doctor` the way a bare `.output()` would.
fn version_output(binary: &str) -> Option<String> {
    use std::process::Stdio;
    use std::sync::mpsc;
    let mut cmd = omnix::process::command(binary);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = cmd.spawn().ok()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let output = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// PATH, then `%USERPROFILE%\.local\bin\claude.exe` on Windows (the
/// installer's own default there: `C:\Users\<you>\.local\bin\claude.exe`,
/// Claude Code 2.1.274) or `~/.local/bin/claude` elsewhere. No Claude desktop app bundled copy of the CLI is
/// searched: unlike Codex's desktop app (`codex_finds`), the Claude desktop
/// app (`%LOCALAPPDATA%\Claude`) carries no `claude.exe` of its own; if a
/// future build of that app ships one, this is the one spot to add it.
pub fn find_claude_binary(explicit: Option<&str>) -> Option<String> {
    if let Some(c) = explicit
        && version_output(c).is_some()
    {
        return Some(c.to_string());
    }
    if version_output("claude").is_some() {
        return Some("claude".into());
    }
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?;
    let candidate = PathBuf::from(home)
        .join(".local")
        .join("bin")
        .join(if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        });
    let candidate = candidate.to_str()?.to_string();
    if version_output(&candidate).is_some() {
        return Some(candidate);
    }
    None
}

/// `setup claude_code`'s error when `find_claude_binary` finds nothing,
/// naming the per user path it looked at on this platform.
fn claude_not_found() -> String {
    let at = if cfg!(windows) {
        "%USERPROFILE%\\.local\\bin\\claude.exe"
    } else {
        "~/.local/bin/claude"
    };
    format!("claude not found on PATH or at {at}; pass --binary <path>")
}

/// One `codex` binary discovery found: its path and what `--version` said.
#[derive(Debug, Clone, PartialEq)]
pub struct CodexFound {
    pub path: String,
    pub version: String,
}

/// The `codex` on PATH and the Codex desktop app's bundled one, each when
/// present and answering `--version`.
#[derive(Debug, Clone, PartialEq)]
pub struct CodexFinds {
    pub path: Option<CodexFound>,
    pub bundle: Option<CodexFound>,
}

impl CodexFinds {
    /// The one setup records: PATH's, the app's bundle only when PATH has
    /// none. The bundle can lag the CLI, and the CLI is what the user
    /// updates.
    pub fn chosen(&self) -> Option<&CodexFound> {
        self.path.as_ref().or(self.bundle.as_ref())
    }
}

/// Both `codex` binaries on this machine, read from the process's `PATH`
/// and `LOCALAPPDATA`.
pub fn codex_finds() -> CodexFinds {
    find_codex(
        std::env::var_os("PATH").as_deref(),
        std::env::var_os("LOCALAPPDATA").as_deref(),
        &version_output,
    )
}

/// `codex_finds` over a given `PATH` and `LOCALAPPDATA`, asking `version`
/// for each candidate's `--version`, so a test lays out both without
/// touching the process's environment.
fn find_codex(
    path_var: Option<&std::ffi::OsStr>,
    local_app_data: Option<&std::ffi::OsStr>,
    version: &dyn Fn(&str) -> Option<String>,
) -> CodexFinds {
    let found = |p: PathBuf| {
        let path = p.to_str()?.to_string();
        let version = version(&path)?;
        Some(CodexFound { path, version })
    };
    let names: &[&str] = if cfg!(windows) {
        &["codex.exe", "codex.cmd", "codex.bat", "codex.ps1"]
    } else {
        &["codex"]
    };
    let on_path = path_var.and_then(|var| {
        std::env::split_paths(var)
            .flat_map(|dir| names.iter().map(move |n| dir.join(n)))
            .filter(|p| p.is_file())
            .filter_map(launchable_codex)
            .find_map(found)
    });
    let bundle = local_app_data.and_then(|base| {
        let bin_dir = PathBuf::from(base).join("OpenAI").join("Codex").join("bin");
        let mut all: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(&bin_dir)
            .ok()?
            .filter_map(|e| e.ok())
            .map(|e| e.path().join("codex.exe"))
            .filter(|p| p.is_file())
            .filter_map(|p| Some((p.metadata().and_then(|m| m.modified()).ok()?, p)))
            .collect();
        all.sort();
        found(all.pop()?.1)
    });
    CodexFinds {
        path: on_path,
        bundle,
    }
}

/// What to run for a `codex` found on PATH. npm installs a shim (`codex.cmd`
/// and `codex.ps1` on Windows, a symlink to `bin/codex.js` elsewhere) that
/// starts node, which starts the native binary its platform package carries;
/// the native binary is taken when the package holds it, so no node sits
/// between Omnix and the CLI. A `.cmd` or `.bat` shim that resolves to
/// nothing is run as it is (Rust runs a batch file through `cmd`); a `.ps1`
/// cannot be, so it is skipped.
fn launchable_codex(found: PathBuf) -> Option<PathBuf> {
    let ext = found
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());
    match ext.as_deref() {
        Some("cmd" | "bat" | "ps1") => {
            let package = found
                .parent()?
                .join("node_modules")
                .join("@openai")
                .join("codex");
            match native_codex_in(&package) {
                Some(native) => Some(native),
                None if ext.as_deref() == Some("ps1") => None,
                None => Some(found),
            }
        }
        Some("exe") => Some(found),
        _ => {
            let real = std::fs::canonicalize(&found).unwrap_or_else(|_| found.clone());
            if real.file_name().is_some_and(|n| n == "codex.js")
                && let Some(package) = real.parent().and_then(Path::parent)
                && let Some(native) = native_codex_in(package)
            {
                return Some(native);
            }
            Some(found)
        }
    }
}

/// The native binary an npm `@openai/codex` package at `package` launches
/// (`bin/codex.js`' `findCodexExecutable`): `vendor/<triple>/bin/codex[.exe]`
/// inside the platform package (`@openai/codex-<os>-<arch>`, nested under
/// the package or hoisted beside it) or the package itself, for this
/// machine's architecture and OS.
fn native_codex_in(package: &Path) -> Option<PathBuf> {
    let exe = if cfg!(windows) { "codex.exe" } else { "codex" };
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let mut vendors = vec![package.join("vendor")];
    let mut scopes = vec![package.join("node_modules").join("@openai")];
    scopes.extend(package.parent().map(Path::to_path_buf));
    for scope in scopes {
        for entry in std::fs::read_dir(&scope).into_iter().flatten().flatten() {
            if entry.file_name().to_string_lossy().starts_with("codex-") {
                vendors.push(entry.path().join("vendor"));
            }
        }
    }
    vendors.iter().find_map(|vendor| {
        std::fs::read_dir(vendor)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|t| {
                let triple = t.file_name().to_string_lossy().to_string();
                triple.starts_with(std::env::consts::ARCH) && triple.contains(os)
            })
            .flat_map(|t| ["bin", "codex"].map(|sub| t.path().join(sub).join(exe)))
            .find(|p| p.is_file())
    })
}

/// The `codex` setup records: PATH's, else the app's bundle; `None` when
/// neither answers `--version`.
pub fn find_codex_binary() -> Option<String> {
    codex_finds().chosen().map(|f| f.path.clone())
}

/// The lines `omnix setup codex` prints about what it found: both binaries
/// and which it chose when both exist, else the one.
fn codex_choice_lines(finds: &CodexFinds) -> Vec<String> {
    match (&finds.path, &finds.bundle) {
        (Some(path), Some(bundle)) => vec![
            format!(
                "omnix setup codex: on PATH {} at {}",
                path.version, path.path
            ),
            format!(
                "omnix setup codex: the Codex app's bundle {} at {}",
                bundle.version, bundle.path
            ),
            "omnix setup codex: chose the one on PATH (`--binary <path>` picks another)".into(),
        ],
        _ => finds
            .chosen()
            .map(|f| vec![format!("omnix setup codex: {} at {}", f.version, f.path)])
            .unwrap_or_default(),
    }
}

/// What a setup did to the `default` route (`add_to_default_route`).
#[derive(Debug, PartialEq)]
enum RouteChange {
    /// No default route was configured; one was written with the candidate.
    Wrote,
    /// The candidate was appended last to the user's default route.
    Appended,
    /// The default route already listed the candidate's provider and model.
    Present,
}

/// Whether a default route exists for a setup to keep: the built in one
/// (`config::default_routes`, on `anthropic`) is live because an Anthropic
/// key resolves, or `config.toml` names `[routes.default]` with other
/// candidates than the built in one. Any `cfg.save` writes the built in
/// route into the file, so the file naming it alone says nothing of the
/// user.
fn default_route_exists(home: &Path, cfg: &Config, anthropic_key: bool) -> Result<bool> {
    let built_in = crate::config::default_candidates("anthropic");
    Ok(anthropic_key
        || (crate::config::writes_default_route(home)?
            && cfg
                .routes
                .get("default")
                .is_some_and(|r| r.candidates != built_in)))
}

/// The one rule every setup that writes a route keeps:
/// an existing default route's candidates are the user's failover chain,
/// in the user's order, so `candidate` is appended last and nothing is
/// replaced or reordered; only where no default route exists is one written,
/// holding `candidate` alone.
fn add_to_default_route(
    cfg: &mut Config,
    exists: bool,
    candidate: omnix::router::Candidate,
) -> RouteChange {
    if exists && let Some(route) = cfg.routes.get_mut("default") {
        if route
            .candidates
            .iter()
            .any(|c| c.provider == candidate.provider && c.model == candidate.model)
        {
            return RouteChange::Present;
        }
        route.candidates.push(candidate);
        return RouteChange::Appended;
    }
    cfg.routes.insert(
        "default".into(),
        omnix::router::Route {
            candidates: vec![candidate],
            floor: None,
            budget_usd: 1.0,
        },
    );
    RouteChange::Wrote
}

/// Writes `candidate` into the default route by `add_to_default_route`'s
/// rule and returns the line a setup prints about it.
fn setup_default_route(
    home: &Path,
    cfg: &mut Config,
    setup: &str,
    candidate: omnix::router::Candidate,
) -> Result<String> {
    let name = format!("{}/{}", candidate.provider, candidate.model);
    let anthropic_key = crate::keys::resolve("anthropic").ok().flatten().is_some();
    let exists = default_route_exists(home, cfg, anthropic_key)?;
    let change = add_to_default_route(cfg, exists, candidate);
    let chain: Vec<String> = cfg.routes["default"]
        .candidates
        .iter()
        .map(|c| format!("{}/{}", c.provider, c.model))
        .collect();
    Ok(match change {
        RouteChange::Wrote => {
            format!(
                "omnix setup {setup}: no default route was configured; default route now {name}"
            )
        }
        RouteChange::Appended => format!(
            "omnix setup {setup}: appended {name} last to the default route, now {}; its candidates are a failover chain in your order, so reorder [routes.default] in config.toml to put it first",
            chain.join(", ")
        ),
        RouteChange::Present => format!(
            "omnix setup {setup}: the default route already lists {name}; left as it was ({})",
            chain.join(", ")
        ),
    })
}

/// `omnix setup claude_code [--binary <path>]` (`docs/omnix.md` 4.3, ADR-46):
/// finds the unmodified `claude` binary (`find_claude_binary`), confirms it
/// runs, writes `[providers.claude_code] binary`, and adds
/// `claude_code`/`claude-sonnet-5-5` (`config::default_candidates`) to the
/// default route by `add_to_default_route`'s rule: the other plan models are
/// picked per turn from `GET /routes`' `models`.
pub fn setup_claude_code(home: &Path, binary: Option<String>) -> Result<i32> {
    let binary = find_claude_binary(binary.as_deref()).with_context(claude_not_found)?;
    let version = version_output(&binary).unwrap_or_default();
    let mut cfg = Config::load(home)?;
    cfg.providers.claude_code.binary = Some(binary.clone());
    let candidate = crate::config::default_candidates("claude_code").remove(0);
    let route_line = setup_default_route(home, &mut cfg, "claude_code", candidate)?;
    cfg.save(home)?;
    println!("omnix setup claude_code: {version} at {binary}");
    println!("{route_line}");
    Ok(0)
}

/// `omnix setup codex [--binary <path>]` (`docs/omnix.md` 4.3, ADR-46):
/// records the `codex` on PATH, the Codex desktop app's bundled one only
/// when PATH has none (`codex_finds`), or `--binary` as given; then adds
/// `codex`/`gpt-6-astra` at effort high to the default route by
/// `add_to_default_route`'s rule.
pub fn setup_codex(home: &Path, binary: Option<String>) -> Result<i32> {
    let (binary, lines) = match binary {
        Some(b) => {
            let version = version_output(&b)
                .with_context(|| format!("`{b} --version` did not answer; is it codex?"))?;
            (
                b.clone(),
                vec![format!("omnix setup codex: {version} at {b}")],
            )
        }
        None => {
            let finds = codex_finds();
            let chosen = finds.chosen().map(|f| f.path.clone()).with_context(|| {
                "codex not found on PATH or under the Codex desktop app's bundled bin folder; pass --binary <path>"
            })?;
            (chosen, codex_choice_lines(&finds))
        }
    };
    let mut cfg = Config::load(home)?;
    cfg.providers.codex.binary = Some(binary);
    let candidate = omnix::router::Candidate {
        provider: "codex".into(),
        model: "gpt-6-astra".into(),
        effort: Some("high".into()),
    };
    let route_line = setup_default_route(home, &mut cfg, "codex", candidate)?;
    cfg.save(home)?;
    for line in lines {
        println!("{line}");
    }
    println!("{route_line}");
    Ok(0)
}

/// The bare `omnix setup` (no subcommand, `docs/omnix.md`'s "Install" row):
/// one line per provider naming whether it is already usable, and whether
/// the two subscription transports' own binaries were found on this
/// machine, never running a network probe of its own (that is what `omnix
/// doctor` is for).
pub fn setup_bare(_home: &Path) -> Result<i32> {
    let has = |p: &str| crate::keys::resolve(p).ok().flatten().is_some();
    println!("omnix setup: providers");
    println!(
        "  anthropic   key {}",
        if has("anthropic") {
            "present"
        } else {
            "missing"
        }
    );
    println!(
        "  openai      key {}",
        if has("openai") { "present" } else { "missing" }
    );
    println!(
        "  deepseek    key {}",
        if has("deepseek") {
            "present"
        } else {
            "missing"
        }
    );
    println!("  local       no key needed (an Ollama-compatible endpoint)");
    match find_claude_binary(None) {
        Some(bin) => println!(
            "  claude_code found at {bin}; run `omnix setup claude_code` to spend a Claude subscription instead of an api key"
        ),
        None => println!(
            "  claude_code not found (checked PATH and %USERPROFILE%\\.local\\bin\\claude)"
        ),
    }
    match find_codex_binary() {
        Some(bin) => println!(
            "  codex       found at {bin}; run `omnix setup codex` to spend a ChatGPT subscription instead of an api key"
        ),
        None => println!(
            "  codex       not found (checked PATH and the Codex desktop app's bundled bin folder)"
        ),
    }
    println!(
        "pick one: `omnix setup anthropic`, `omnix setup openai`, `omnix setup deepseek`, `omnix setup local`, `omnix setup claude_code`, or `omnix setup codex`"
    );
    Ok(0)
}

/// `omnix setup browser [--node <path>]` (`docs/omnix.md` 4.16, ADR-47):
/// installs the pinned Playwright MCP sidecar under
/// `~/.omnix/browser/sidecar` with the npm that ships beside `node` (on PATH,
/// or at fnm's default alias, `browser_sidecar::find_node`'s rule), then writes `[browser] enabled = true`
/// so the next session offers the browser tool set. Never turns it on when
/// the install itself fails: a broken sidecar should read as "not set up",
/// not silently offer tools that will error on first use.
pub fn setup_browser(home: &Path, node: Option<String>) -> Result<i32> {
    let node = crate::browser_sidecar::find_node(node.as_deref().unwrap_or("node"))?;
    let paths = crate::browser_sidecar::Paths::new(home);
    crate::browser_sidecar::install(&node, &paths)?;
    let version = crate::browser_sidecar::installed_version(&paths)
        .context("installed but its version could not be read back")?;
    let mut cfg = Config::load(home)?;
    cfg.browser.enabled = true;
    cfg.browser.node = node.clone();
    cfg.save(home)?;
    println!(
        "omnix setup browser: playwright mcp {version} under {}, node `{node}`, browser enabled",
        paths.sidecar.display()
    );
    Ok(0)
}

/// `omnix dictation bench [--wav <file>]` (the 700 ms
/// target in `docs/omnix.md` 4.13). Runs the
/// configured engine on a ten second clip, either `--wav` or a fixed forty
/// word sentence synthesised through Windows `System.Speech`, prints wall
/// time, word count, pass or fail, and word errors, and writes the numbers
/// to `~/.omnix/dictation.json` the doctor already reads.
pub fn dictation_bench(home: &Path, cfg: &Config, wav: Option<PathBuf>) -> Result<i32> {
    let samples = match wav {
        Some(path) => omnix::dictation::bench::load_wav(&path)?,
        None => {
            let tmp = home.join("dictation-bench.wav");
            omnix::dictation::bench::synthesize_reference_wav(&tmp)
                .context("synthesise the bench clip through Windows System.Speech")?;
            let samples = omnix::dictation::bench::load_wav(&tmp)?;
            let _ = std::fs::remove_file(&tmp);
            samples
        }
    };
    let transcriber = crate::tui::dictation::build_transcriber(&cfg.dictation);
    let result = omnix::dictation::run_bench(transcriber.as_ref(), &samples)?;
    println!(
        "dictation bench: {:.3}s, {} words, {} word errors, {}",
        result.seconds,
        result.word_count,
        result.word_errors,
        if result.pass {
            "pass (under 700ms)"
        } else {
            "fail (over 700ms)"
        }
    );
    println!("dictation bench: heard \"{}\"", result.text);
    crate::tui::dictation::record_latency(home, result.seconds)?;
    Ok(if result.pass { 0 } else { 1 })
}

/// `omnix dictation serve [--model <tiny.en|base.en|small.en>]`: starts the
/// local whisper.cpp sidecar in the foreground (`docs/omnix.md` 4.13),
/// refusing with the setup command in the error when the binary or the
/// named model is not installed, and blocking until it exits or the
/// operator interrupts the process (`Ctrl+C`); dropping the returned
/// `SidecarChild` on the way out kills the child so no orphaned
/// `whisper-server.exe` survives this process. With no `--model`, serves
/// whichever installed model `sidecar::serve`'s own default picks
/// (`tiny.en` first).
pub fn dictation_serve(home: &Path, model: Option<String>) -> Result<i32> {
    let model = model
        .map(|m| omnix::dictation::sidecar::Model::parse(&m))
        .transpose()?;
    let mut sidecar =
        omnix::dictation::sidecar::serve(home, std::time::Duration::from_secs(30), model)?;
    let paths = omnix::dictation::sidecar::Paths::new(home);
    println!(
        "dictation serve: listening on http://{}:{}",
        omnix::dictation::sidecar::DEFAULT_HOST,
        omnix::dictation::sidecar::DEFAULT_PORT
    );
    println!(
        "dictation serve: {}",
        omnix::dictation::sidecar::start_command_line(&paths, &sidecar.model_path)
    );
    // Keep the child alive (and killed on drop) until this process itself is
    // asked to stop; `serve` has no further work of its own once the
    // sidecar answers, the same "block until interrupted" shape `omnix
    // serve` (apps/omnix/src/serve.rs) already has for the session server.
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        if !sidecar.alive() {
            println!("dictation serve: whisper-server exited");
            return Ok(1);
        }
    }
}

/// `registry::build` for a command that may run a subscription CLI (`omnix
/// run`, `omnix bench`, `omnix setup`'s probe), plus a handler that kills
/// every one still running before this process exits (`Provider::shutdown`):
/// the CLI sits in its own process group on Unix, so neither the terminal's
/// Ctrl+C nor the SIGHUP of a closed terminal window ever reaches it.
pub(crate) fn providers_killed_on_exit(
    cfg: &Config,
) -> Result<Arc<BTreeMap<String, Box<dyn Provider>>>> {
    let providers = Arc::new(registry::build(cfg)?);
    let held = providers.clone();
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        let code = rt.block_on(async { exit_signal().await });
        for provider in held.values() {
            provider.shutdown();
        }
        std::process::exit(code);
    });
    Ok(providers)
}

/// Waits for the signal that ends this process and returns the exit code
/// its default action would have given: Ctrl+C (130), and on Unix also
/// SIGHUP (129, the terminal closed) and SIGTERM (143). The Unix handlers
/// are installed by the call itself, inside a runtime, not by the first
/// poll: a signal that lands between the call and the await is kept, not
/// answered by the default action that kills the process. Elsewhere the
/// body is only the returned future, which clippy would make an `async fn`.
#[cfg_attr(not(unix), allow(clippy::manual_async_fn))]
pub(crate) fn exit_signal() -> impl Future<Output = i32> {
    #[cfg(unix)]
    let signals = {
        use tokio::signal::unix::{SignalKind, signal};
        match (
            signal(SignalKind::interrupt()),
            signal(SignalKind::hangup()),
            signal(SignalKind::terminate()),
        ) {
            (Ok(int), Ok(hup), Ok(term)) => Some((int, hup, term)),
            _ => None,
        }
    };
    async move {
        #[cfg(unix)]
        if let Some((mut int, mut hup, mut term)) = signals {
            return tokio::select! {
                _ = int.recv() => 130,
                _ = hup.recv() => 129,
                _ = term.recv() => 143,
            };
        }
        let _ = tokio::signal::ctrl_c().await;
        130
    }
}

/// `omnix run`'s flags.
pub struct RunArgs {
    pub capability: Option<String>,
    pub schema: Option<PathBuf>,
    pub model: Option<String>,
    pub system: Option<String>,
    pub as_json: bool,
    pub stream: bool,
    pub tools: bool,
    pub output: crate::Output,
    /// `--mod-dir`: mod folders loaded for this run (`docs/omnix.md` 4.18).
    pub mod_dirs: Vec<PathBuf>,
}

pub fn run(home: &Path, args: RunArgs, prompt: String) -> Result<i32> {
    let RunArgs {
        capability,
        schema,
        model,
        system,
        as_json,
        stream,
        tools,
        output,
        mod_dirs,
    } = args;
    #[cfg(feature = "mods")]
    let _mods = start_mods(home, mod_dirs);
    #[cfg(not(feature = "mods"))]
    let _ = mod_dirs;
    // A run that fails before it starts (a
    // config, a schema, the working directory) still answers in the shape
    // asked, under the id it would have run as.
    let run_id = ids::new_run_id();
    let named = capability.clone().unwrap_or_else(|| "default".into());
    let result = if tools {
        run_with_tools(home, &run_id, capability, model, system, output, prompt)
    } else {
        run_plain(
            home, &run_id, capability, schema, model, system, as_json, stream, output, prompt,
        )
    };
    // An async hook still running dies with the run,
    // everything it started included, as it would at a session's end.
    omnix::conventions::hooks::end_async(Some(home), &run_id);
    // One edge stays: a plain run whose `write_log` fails after its `end`
    // was logged and streamed answers here again, a second `end` (`error`)
    // after the first; a failing log write is the only way there.
    result.inspect_err(|e| {
        if output != crate::Output::Text {
            let dir = home.join("runs").join(&run_id);
            answer_failure(&dir, &run_id, &named, "error", &format!("{e:#}"), output);
        }
    })
}

/// `omnix run` with no `--tools`: one request through the router.
#[allow(clippy::too_many_arguments)]
fn run_plain(
    home: &Path,
    run_id: &str,
    capability: Option<String>,
    schema: Option<PathBuf>,
    model: Option<String>,
    system: Option<String>,
    as_json: bool,
    stream: bool,
    output: crate::Output,
    prompt: String,
) -> Result<i32> {
    let run_id = run_id.to_string();
    let cfg = Config::load(home)?;
    cfg.compact.install()?;
    omnix::process::set_env_allow(cfg.tools.env_allow.clone());
    omnix::conventions::mcp::set_remote_env_allow(cfg.tools.mcp_env_allow.clone());
    omnix::process::set_job_timeout(cfg.tools.job_timeout_secs);
    let providers = providers_killed_on_exit(&cfg)?;
    let capability = capability.unwrap_or_else(|| "default".into());

    let mut routes = cfg.routes.clone();
    let route_key = if routes.contains_key(&capability) {
        capability.clone()
    } else {
        "default".to_string()
    };
    if let Some(m) = &model {
        // `--model` pins the request to one candidate: the chosen route's
        // first candidate, model replaced, every other candidate dropped so
        // the router cannot silently fall back to an unwanted model.
        if let Some(route) = routes.get_mut(&route_key)
            && let Some(first) = route.candidates.first_mut()
        {
            first.model = m.clone();
            route.candidates.truncate(1);
        }
    }
    let budget_usd = routes.get(&route_key).map_or(1.0, |r| r.budget_usd);

    let output_schema = match &schema {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("read {}", path.display()))?;
            Some(
                serde_json::from_str(&text)
                    .with_context(|| format!("parse {} as JSON", path.display()))?,
            )
        }
        None => None,
    };

    let mut prices = omnix::prices::default_table();
    prices.extend(cfg.prices.clone());

    // `~/.omnix/scores.json` (`omnix bench`), reshaped per capability into
    // what `Router::pick` reads; a missing file is `Scores::default()`, so a
    // fresh install routes on cooldown alone.
    let scores = Scores::load(home).unwrap_or_default();
    let router_scores = scores
        .0
        .keys()
        .map(|cap| (cap.clone(), for_router(&scores, cap)))
        .collect();

    let mut router = Router::new(routes, cfg.cooldown_secs).with_scores(router_scores);
    let cwd = std::env::current_dir().context("read the current directory")?;
    let hooks =
        crate::turn::session_runner(home, &cwd, &crate::turn::user_home(), &run_id, None, None);
    let prompt_text = prompt.clone();
    let Ok((system, content, _)) = workspace_turn(
        &hooks,
        &run_id,
        &cwd,
        &router,
        &providers,
        &capability,
        system,
        prompt,
    )
    .map_err(|blocked| {
        eprintln!("{blocked}");
        let dir = home.join("runs").join(&run_id);
        answer_failure(
            &dir,
            &run_id,
            &capability,
            "halted",
            &blocked.to_string(),
            output,
        );
    }) else {
        return Ok(1);
    };
    let req = Request {
        model: String::new(),
        system,
        messages: vec![Message {
            role: Role::User,
            content,
        }],
        output_schema,
        effort: None,
        max_output_tokens: None,
        tools: Vec::new(),
        timeout_secs: 0,
        cache_key: Some(run_id.clone()),
        max_budget_usd: budget_usd,
        // Resolved by `Router::run` from the picked candidate's price row
        // (`docs/omnix.md` 1b, 4.7), not here.
        context_window: 0,
        last_input_tokens: 0,
    };

    // `--stream` prints each text delta as it arrives, flushed immediately
    // so it shows up in a terminal with no line buffering to wait out;
    // everything else this sink sees (tool calls, usage, stop) is not
    // printed here, only used below the same way the non-streaming path
    // already reads it off `outcome.response`.
    let started = omnix::providers::limits::now_secs();
    #[cfg(feature = "mods")]
    let turn = ModsTurn::start(&hooks, &run_id, &req.messages);
    let outcome = {
        let mut print_delta = |ev: StreamEvent| {
            if let StreamEvent::TextDelta(text) = ev {
                print!("{text}");
                let _ = std::io::stdout().flush();
            }
        };
        let sink: Option<&mut dyn FnMut(StreamEvent)> = if stream && output == crate::Output::Text {
            Some(&mut print_delta)
        } else {
            None
        };
        let budget = Budget {
            max_usd: budget_usd,
            prices: &prices,
        };
        match router.run(&capability, &req, &providers, sink, Some(budget)) {
            Ok(o) => o,
            Err(e) => {
                // Claude Code's StopFailure, as a server turn
                // that failed on an API error fires it.
                crate::turn::stop_failure(Some(&hooks), &e.to_string());
                #[cfg(feature = "mods")]
                turn.complete(&hooks, "", "error", None);
                eprintln!("error: {e:#}");
                // A failed run still answers
                // in the shape asked, its status and reason said.
                let dir = home.join("runs").join(&run_id);
                answer_failure(
                    &dir,
                    &run_id,
                    &capability,
                    "error",
                    &format!("{e:#}"),
                    output,
                );
                return Ok(if e.to_string().contains("no candidate") {
                    2
                } else {
                    1
                });
            }
        }
    };

    let text: String = outcome
        .response
        .message
        .content
        .iter()
        .filter_map(|b| match b {
            Block::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");

    let cost = if outcome.candidate.provider == "local" {
        Some(0.0)
    } else {
        omnix::prices::cost(
            &outcome.response.usage,
            omnix::prices::rate_at(&prices, &outcome.candidate.model, started),
        )
    };

    #[cfg(feature = "mods")]
    turn.complete(
        &hooks,
        &text,
        "answer",
        serde_json::to_value(outcome.response.usage).ok(),
    );
    let dir = home.join("runs").join(&run_id);
    write_log(
        &dir,
        &run_id,
        &capability,
        &prompt_text,
        &outcome,
        started,
        output,
    )?;

    if output == crate::Output::Json {
        print_final(&run_id, "done", None, &outcome.response.usage, cost, &text);
    } else if output == crate::Output::StreamJson {
        // Every item is already on stdout, one line each.
    } else if as_json {
        println!(
            "{}",
            json!({
                "answer": text,
                "usage": outcome.response.usage,
                "cost_usd": cost,
                "route": {
                    "capability": capability,
                    "provider": outcome.candidate.provider,
                    "model": outcome.candidate.model,
                    "context_window": outcome.context_window,
                },
                "run_id": run_id,
            })
        );
    } else if stream {
        // The answer is already on stdout, one delta at a time; this only
        // closes the line the deltas left open.
        println!();
    } else {
        println!("{text}");
    }
    eprintln!(
        "usage: input={} output={} cache_read={} cache_write={} reasoning={}",
        outcome.response.usage.input,
        outcome.response.usage.output,
        outcome.response.usage.cache_read,
        outcome.response.usage.cache_write,
        outcome.response.usage.reasoning,
    );
    eprintln!(
        "cost: {}",
        omnix::prices::cost_label(&outcome.candidate.provider, cost)
    );
    eprintln!(
        "route: {capability} -> {}/{} (run {run_id})",
        outcome.candidate.provider, outcome.candidate.model
    );
    Ok(0)
}

/// `omnix run --tools`: the tool loop over `LocalTools` rooted at the
/// current directory, a terminal prompt standing in for the session
/// approval flow `omnix serve` has (`docs/omnix.md` 4.11), one line per tool
/// call as it happens rather than the deltas `--stream` prints.
fn run_with_tools(
    home: &Path,
    run_id: &str,
    capability: Option<String>,
    model: Option<String>,
    system: Option<String>,
    output: crate::Output,
    prompt: String,
) -> Result<i32> {
    let cfg = Config::load(home)?;
    cfg.compact.install()?;
    omnix::process::set_env_allow(cfg.tools.env_allow.clone());
    omnix::conventions::mcp::set_remote_env_allow(cfg.tools.mcp_env_allow.clone());
    omnix::process::set_job_timeout(cfg.tools.job_timeout_secs);
    let providers = providers_killed_on_exit(&cfg)?;
    let capability = capability.unwrap_or_else(|| "default".into());

    let mut routes = cfg.routes.clone();
    let route_key = if routes.contains_key(&capability) {
        capability.clone()
    } else {
        "default".to_string()
    };
    if let Some(m) = &model
        && let Some(route) = routes.get_mut(&route_key)
        && let Some(first) = route.candidates.first_mut()
    {
        first.model = m.clone();
        route.candidates.truncate(1);
    }
    // The route's `budget_usd` caps the
    // whole run, as it caps a server turn (`docs/omnix.md` 4.3), $1.00 when
    // the route sets none (`config.rs`); before, `--tools` ran with no cap.
    let budget_usd = routes.get(&route_key).map_or(1.0, |r| r.budget_usd);

    let run_id = run_id.to_string();
    let mut router = Router::new(routes, cfg.cooldown_secs);
    let cwd = std::env::current_dir().context("read the current directory")?;
    let user_home = crate::turn::user_home();
    let hooks = crate::turn::session_runner(home, &cwd, &user_home, &run_id, None, None);
    let prompt_text = prompt.clone();
    let Ok((system, content, loaded)) = workspace_turn(
        &hooks,
        &run_id,
        &cwd,
        &router,
        &providers,
        &capability,
        system,
        prompt,
    )
    .map_err(|blocked| {
        eprintln!("{blocked}");
        let dir = home.join("runs").join(&run_id);
        answer_failure(
            &dir,
            &run_id,
            &capability,
            "halted",
            &blocked.to_string(),
            output,
        );
    }) else {
        return Ok(1);
    };
    // The folder's MCP servers for this run, a project
    // server the user has not trusted left out with a line saying so.
    let dir = home.join("runs").join(&run_id);
    let (mcp, mcp_tools) = crate::mcp_routes::for_run(home, &cwd, &user_home, &dir);
    let system = match mcp.instructions("run") {
        extra if extra.is_empty() => system,
        extra if system.is_empty() => extra,
        extra => format!("{system}\n\n{extra}"),
    };
    let req = Request {
        model: String::new(),
        system,
        messages: vec![Message {
            role: Role::User,
            content,
        }],
        output_schema: None,
        effort: None,
        max_output_tokens: None,
        tools: Vec::new(),
        timeout_secs: 0,
        max_budget_usd: 0.0,
        cache_key: Some(run_id.clone()),
        // Resolved by `Router::run` from the picked candidate's price row
        // (`docs/omnix.md` 1b, 4.7), not here.
        context_window: 0,
        last_input_tokens: 0,
    };

    // The server's own-loop stack, less what needs a session: a folder's
    // CLAUDE.md on the first read under it (`Nested`), under the
    // workspace's rules and hooks (`Governed`), a park asking here.
    let mut local = LocalTools::new(cwd.clone());
    let sandbox = run_sandbox(home, &run_id, &cwd, &user_home);
    local.command.sandbox = Some(sandbox.clone());
    let rules = mcp_tools.govern(Rules::from_settings(
        &settings::load(&cwd, &user_home).permissions,
    ));
    let local = omnix::tools::brain::Combined::new(local, mcp_tools);
    let nested = Nested::new(&local, &cwd, &user_home, &loaded.files);
    let governed = Governed::new(&nested, rules, hooks, cwd.clone());
    let handler = TerminalTools {
        governed: &governed,
        allowed: Mutex::new(HashSet::new()),
        sandbox,
    };
    // The route's tool profile (`[tools.profiles]`).
    let handler = omnix::tools::Profiled {
        inner: &handler,
        profile: cfg.tools.profile(&capability)?,
    };

    let mut log = RunLog::new(&dir, &run_id).with_prompt(prompt_text);
    if output == crate::Output::StreamJson {
        log = log.with_broadcast_seq(print_item);
    }
    let mut prices = omnix::prices::default_table();
    prices.extend(cfg.prices.clone());

    #[cfg(feature = "mods")]
    let turn = handler
        .inner
        .hooks()
        .map(|hooks| (hooks, ModsTurn::start(hooks, &run_id, &req.messages)));
    let started = omnix::providers::limits::now_secs();
    let result = run::run(
        &mut router,
        &providers,
        &capability,
        req,
        &handler,
        &mut log,
        &prices,
        Limits {
            max_turns: 25,
            max_budget_usd: budget_usd,
            output_cap_bytes: omnix::truncate::DEFAULT_OUTPUT_CAP,
            should_stop: None,
            output_policy: None,
        },
        None,
    );
    // Claude Code's StopFailure for a run that ended on an API
    // error, as the server fires it: never for a Stop, a refusal, or a
    // reply the claude CLI gave, which fires its own.
    match &result {
        Err(e) => crate::turn::stop_failure(handler.inner.hooks(), &e.to_string()),
        Ok(r) => {
            if let RunStatus::Error(message) = &r.status
                && message != "aborted"
                && !run::is_refused(message)
                && r.candidate
                    .as_ref()
                    .is_none_or(|c| c.provider != "claude_code")
            {
                crate::turn::stop_failure(handler.inner.hooks(), message);
            }
        }
    }
    // The hooks' lines for the user (`systemMessage`, a failed hook), as
    // `claude -p` prints them.
    for line in handler
        .inner
        .hooks()
        .map(Runner::take_notices)
        .unwrap_or_default()
    {
        eprintln!("{line}");
    }

    let result = match result {
        Ok(r) => r,
        Err(e) => {
            // The mods' turn ends as the run does, as the run without tools
            // ends it.
            #[cfg(feature = "mods")]
            if let Some((hooks, turn)) = &turn {
                turn.complete(hooks, "", "error", None);
            }
            eprintln!("error: {e:#}");
            answer_failure(
                &dir,
                &run_id,
                &capability,
                "error",
                &format!("{e:#}"),
                output,
            );
            return Ok(if e.to_string().contains("no candidate") {
                2
            } else {
                1
            });
        }
    };
    // The route that answered and the run's token usage, as a run without
    // tools and a server turn log them: `omnix runs` prices a run from its
    // `usage` item and `--replay` from its `started_at`.
    let append = |kind: &str, data: Value| -> Result<()> {
        let seq = omnix::log::append_seq(&dir, kind, data.clone())?;
        if output == crate::Output::StreamJson {
            print_item(kind, &data, seq);
        }
        Ok(())
    };
    if let Some(candidate) = &result.candidate {
        append(
            "route",
            json!({"provider": candidate.provider, "model": candidate.model, "effort": candidate.effort, "skipped": [], "context_window": result.context_window}),
        )
        .context("run log route item")?;
    }
    let mut usage = serde_json::to_value(result.usage)?;
    usage["started_at"] = json!(started);
    append("usage", usage).context("run log usage item")?;
    let (status, error) = run_status(&result.status);
    log_end(&dir, &run_id, &capability, status, error.as_deref(), output);

    let text: String = result
        .messages
        .iter()
        .rev()
        .find(|m| m.role == Role::Assistant)
        .map(|m| {
            m.content
                .iter()
                .filter_map(|b| match b {
                    Block::Text { text } => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();
    #[cfg(feature = "mods")]
    if let Some((hooks, turn)) = &turn {
        let reason = match result.status {
            run::RunStatus::Error(_) | run::RunStatus::Halted(_) => "error",
            _ => "answer",
        };
        turn.complete(
            hooks,
            &text,
            reason,
            serde_json::to_value(result.usage).ok(),
        );
    }
    match output {
        crate::Output::Text => println!("{text}"),
        crate::Output::Json => print_final(
            &run_id,
            status,
            error.as_deref(),
            &result.usage,
            result.cost_usd,
            &text,
        ),
        // Every item is already on stdout, one line each.
        crate::Output::StreamJson => {}
    }

    eprintln!(
        "usage: input={} output={} cache_read={} cache_write={} reasoning={}",
        result.usage.input,
        result.usage.output,
        result.usage.cache_read,
        result.usage.cache_write,
        result.usage.reasoning,
    );
    eprintln!(
        "cost: {}",
        omnix::prices::cost_label(
            result
                .candidate
                .as_ref()
                .map_or("", |c| c.provider.as_str()),
            result.cost_usd
        )
    );
    eprintln!("run: {run_id}");
    // `TerminalTools` never returns `ToolOutcome::Proposed` (a call
    // `Governed` would park is decided on the spot), so `RunStatus::Parked`
    // cannot happen here. Any status but `done` is said on stderr as its
    // name and reason and exits 1, in every output mode.
    if !matches!(result.status, RunStatus::Done) {
        match &error {
            Some(reason) => eprintln!("stopped: {status}: {reason}"),
            None => eprintln!("stopped: {status}"),
        }
        return Ok(1);
    }
    Ok(0)
}

/// A run's end as `--output json` and the `end` item name it: `done`,
/// `parked`, `stuck`, `budget`, `max_turns`, `halted`, `aborted` or
/// `error`, and the reason when it is not `done`.
fn run_status(status: &RunStatus) -> (&'static str, Option<String>) {
    match status {
        RunStatus::Done => ("done", None),
        RunStatus::Parked { .. } => ("parked", Some("a call waits for approval".into())),
        RunStatus::Stuck(reason) => ("stuck", Some(reason.clone())),
        RunStatus::Budget => ("budget", Some("the route's budget is spent".into())),
        RunStatus::MaxTurns => ("max_turns", Some("the step limit was reached".into())),
        RunStatus::Halted(reason) => ("halted", Some(reason.clone())),
        RunStatus::Error(message) if message == "aborted" => ("aborted", None),
        RunStatus::Error(message) => ("error", Some(message.clone())),
    }
}

/// A run that ended before an answer: its `end` logged (and streamed) and,
/// under `--output json`, its one line, with no usage and no text.
fn answer_failure(
    dir: &Path,
    run_id: &str,
    capability: &str,
    status: &str,
    error: &str,
    output: crate::Output,
) {
    log_end(dir, run_id, capability, status, Some(error), output);
    if output == crate::Output::Json {
        print_final(run_id, status, Some(error), &Default::default(), None, "");
    }
}

/// Logs the run's `end` item `{status, error?}` (a header first when the
/// run failed before writing one) and, under `--output stream-json`,
/// prints it as the stream's last line, so a script always sees the end.
fn log_end(
    dir: &Path,
    run_id: &str,
    capability: &str,
    status: &str,
    error: Option<&str>,
    output: crate::Output,
) {
    if !dir.join(omnix::log::FILE_NAME).is_file() {
        let _ = omnix::log::write_header(dir, run_id, capability, "", "", &ids::now_string());
    }
    let mut data = json!({"status": status});
    if let Some(error) = error {
        data["error"] = json!(error);
    }
    if let Ok(seq) = omnix::log::append_seq(dir, "end", data.clone())
        && output == crate::Output::StreamJson
    {
        print_item("end", &data, seq);
    }
}

/// `--output stream-json`: one run log item as one JSON
/// line, the log's own `{item, data, seq}`, flushed at once.
fn print_item(kind: &str, data: &Value, seq: u64) {
    println!("{}", json!({"item": kind, "data": data, "seq": seq}));
    let _ = std::io::stdout().flush();
}

/// `--output json`: the run's one line once it ends,
/// its `status` and, when it is not `done`, its `error`.
fn print_final(
    run_id: &str,
    status: &str,
    error: Option<&str>,
    usage: &omnix::model::Usage,
    cost: Option<f64>,
    text: &str,
) {
    let mut line =
        json!({"turn": run_id, "status": status, "usage": usage, "cost": cost, "text": text});
    if let Some(error) = error {
        line["error"] = json!(error);
    }
    println!("{line}");
}

fn write_log(
    dir: &Path,
    id: &str,
    capability: &str,
    prompt: &str,
    outcome: &Outcome,
    request_started: i64,
    output: crate::Output,
) -> Result<()> {
    let append = |kind: &str, data: Value| -> Result<()> {
        let seq = omnix::log::append_seq(dir, kind, data.clone())?;
        if output == crate::Output::StreamJson {
            print_item(kind, &data, seq);
        }
        Ok(())
    };
    omnix::log::write_header(
        dir,
        id,
        capability,
        &outcome.candidate.provider,
        &outcome.candidate.model,
        &ids::now_string(),
    )
    .context("run log header")?;
    append("user", json!({"text": prompt})).context("run log user item")?;
    append(
        "route",
        json!({
            "candidate": outcome.candidate,
            "skipped": outcome.skipped.iter().map(|s| json!({
                "provider": s.candidate.provider,
                "model": s.candidate.model,
                "reason": s.reason,
            })).collect::<Vec<_>>(),
            "context_window": outcome.context_window,
        }),
    )
    .context("run log route item")?;
    append(
        "assistant",
        serde_json::to_value(&outcome.response.message)?,
    )
    .context("run log assistant item")?;
    let mut usage = serde_json::to_value(outcome.response.usage)?;
    usage["started_at"] = json!(request_started);
    append("usage", usage).context("run log usage item")?;
    append("end", json!({"status": "done"})).context("run log end item")
}

pub fn routes(cfg: &Config) -> Result<i32> {
    let mut prices = omnix::prices::default_table();
    prices.extend(cfg.prices.clone());
    for (capability, route) in &cfg.routes {
        println!("{capability}:");
        for c in &route.candidates {
            let price = crate::models::price_label(&c.provider, &c.model, &prices);
            // Cooldowns live in a running server's router; a one shot
            // process has none to show.
            println!(
                "  {}{} / {} price={price}",
                c.provider,
                c.effort
                    .as_ref()
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default(),
                c.model
            );
        }
    }
    Ok(0)
}

/// `omnix models`: the flat list `GET /models` answers, one
/// `provider/model  efforts  context_window  price` line each, or with
/// `json` one array of the same rows. Reads the config and the cached local
/// model list only.
pub fn models(home: &Path, cfg: &Config, json: bool, provider: Option<&str>) -> Result<i32> {
    let mut prices = omnix::prices::default_table();
    prices.extend(cfg.prices.clone());
    let local = probe::cached_local_models(home);
    let rows = crate::models::rows(cfg, &prices, &local, provider);
    if json {
        let rows: Vec<serde_json::Value> = rows.iter().map(crate::models::Row::to_json).collect();
        println!("{}", serde_json::Value::Array(rows));
    } else {
        for row in &rows {
            println!("{}", row.line(&prices));
        }
    }
    Ok(0)
}

pub fn runs(home: &Path, id: Option<String>, replay: bool, cfg: &Config) -> Result<i32> {
    let runs_dir = home.join("runs");
    if let Some(id) = id {
        let dir = runs_dir.join(&id);
        let items = omnix::log::read(&dir).with_context(|| format!("read run `{id}`"))?;
        if replay {
            return replay_run(&items, cfg);
        }
        for item in items {
            println!("{item}");
        }
        return Ok(0);
    }
    if replay {
        anyhow::bail!("--replay needs a run id: `omnix runs <id> --replay`");
    }

    if !runs_dir.is_dir() {
        println!("no runs yet");
        return Ok(0);
    }
    let mut prices = omnix::prices::default_table();
    prices.extend(cfg.prices.clone());

    let mut entries: Vec<_> = std::fs::read_dir(&runs_dir)?
        .filter_map(|e| e.ok())
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let id = entry.file_name().to_string_lossy().to_string();
        let Ok(items) = omnix::log::read(&entry.path()) else {
            continue;
        };
        let Some(header) = items.first() else {
            continue;
        };
        let capability = header["capability"].as_str().unwrap_or("?");
        let model = header["model"].as_str().unwrap_or("?");
        let started_at = started_label(header["started_at"].as_str().unwrap_or("?"));
        let cost = items
            .iter()
            .find(|i| i["item"] == "usage")
            .and_then(|i| omnix::replay::usage_cost(&i["data"], model, &prices));
        let provider = items
            .iter()
            .find(|i| i["item"] == "route")
            .and_then(|i| i["data"]["provider"].as_str())
            .or_else(|| header["provider"].as_str())
            .unwrap_or("");
        let cost_str = omnix::prices::cost_label(provider, cost);
        println!("{id}\t{capability}\t{model}\t{cost_str}\t{started_at}");
    }
    Ok(0)
}

/// A log header's `started_at` for `omnix runs`: the `epoch:<seconds>` the
/// library writes (or bare seconds) as an RFC 3339 UTC time, anything else
/// as written.
fn started_label(raw: &str) -> String {
    raw.strip_prefix("epoch:")
        .unwrap_or(raw)
        .parse::<i64>()
        .ok()
        .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
        .map_or_else(
            || raw.to_string(),
            |at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        )
}

/// `omnix runs <id> --replay` (`docs/omnix.md` 4.6): re-dispatches the
/// run's own read tool calls (a write is reported skipped and never run)
/// to a fresh `LocalTools` rooted at the session's
/// `cwd` (the `session` item `POST /sessions` writes, `apps/omnix/src/
/// serve.rs`; the current directory for a plain `omnix run --tools` log,
/// which never gets one) and prints `omnix::replay::replay`'s report. No
/// network anywhere in this path, and no write: only readers reach
/// `LocalTools`.
fn replay_run(items: &[Value], cfg: &Config) -> Result<i32> {
    let mut prices = omnix::prices::default_table();
    prices.extend(cfg.prices.clone());
    let cwd = items
        .iter()
        .find(|item| item["item"] == "session")
        .and_then(|item| item["data"]["cwd"].as_str())
        .map(PathBuf::from)
        .map(Ok)
        .unwrap_or_else(|| std::env::current_dir().context("read the current directory"))?;
    let handler = LocalTools::new(cwd);
    let report = omnix::replay::replay(items, &handler, &prices);
    for line in report.lines() {
        println!("{line}");
    }
    Ok(0)
}

/// `omnix sandbox clean [folder]`: removes what the
/// Windows sandbox granted on `folder` (the current directory by default).
/// Elsewhere no backend writes an ACL, so there is nothing to take back.
pub fn sandbox_clean(folder: Option<PathBuf>) -> Result<i32> {
    let folder = match folder {
        Some(f) => f,
        None => std::env::current_dir().context("read the current directory")?,
    };
    #[cfg(windows)]
    {
        let removed = omnix::tools::sandbox::windows::remove_grants(&folder)
            .with_context(|| format!("clean {}", folder.display()))?;
        println!(
            "removed {removed} sandbox ACL entries from {} and its protected folders",
            folder.display()
        );
    }
    #[cfg(not(windows))]
    println!(
        "nothing to clean in {}: only the Windows sandbox writes folder ACLs",
        folder.display()
    );
    Ok(0)
}

pub fn doctor(home: &Path, cfg: &Config) -> Result<i32> {
    let providers = registry::build(cfg)?;
    let has_key = |name: &str| Ok(crate::keys::resolve(name)?.is_some());
    let local_models = probe::cached_local_models(home);
    for row in provider_rows(cfg, &providers, &has_key, &local_models)? {
        println!("{row}");
    }
    print_transport_rows(cfg);
    print_dictation_rows(home, cfg);
    print_computer_row(cfg);
    println!("{}", usage_guard_row(cfg));
    print_browser_row(home, cfg);
    print_prices_row(home);
    println!("{}", runs_row(home, cfg));
    println!("{}", idle_compaction_row(cfg));
    for warning in compact_key_warnings(cfg) {
        println!("{warning}");
    }
    print_catalog_rows(home, cfg);
    Ok(0)
}

/// One row per API provider: whether `has_key` finds its key and whether a
/// one token completion on its cheapest model (`probe::cheapest_model`)
/// answers.
fn provider_rows(
    cfg: &Config,
    providers: &BTreeMap<String, Box<dyn Provider>>,
    has_key: &dyn Fn(&str) -> Result<bool>,
    local_models: &[String],
) -> Result<Vec<String>> {
    let mut rows = Vec::new();
    for name in ["anthropic", "openai", "deepseek", "local"] {
        let key_present = name == "local" || has_key(name)?;
        let reachable = match (
            providers.get(name),
            probe::cheapest_model(name, cfg, local_models),
        ) {
            (Some(p), Some(model)) => probe::probe(p.as_ref(), &model),
            _ => false,
        };
        let key_col = if name == "local" {
            "n/a"
        } else if key_present {
            "present"
        } else {
            "missing"
        };
        rows.push(format!(
            "{name}: key {key_col}, endpoint {}",
            if reachable {
                "reachable"
            } else {
                "not reachable"
            }
        ));
    }
    Ok(rows)
}

/// One row per provider: every model its catalog offers,
/// with the alias and window the server's `GET /routes` gives the picker.
fn print_catalog_rows(home: &Path, cfg: &Config) {
    let mut prices = omnix::prices::default_table();
    prices.extend(cfg.prices.clone());
    let local = probe::cached_local_models(home);
    for provider in [
        "claude_code",
        "codex",
        "anthropic",
        "openai",
        "deepseek",
        "local",
    ] {
        println!("{}", catalog_row(provider, &prices, &local));
    }
}

fn catalog_row(
    provider: &str,
    prices: &std::collections::BTreeMap<String, omnix::prices::Price>,
    local: &[String],
) -> String {
    let entries = omnix::providers::catalog::models(provider, prices, local);
    if entries.is_empty() {
        return format!("models {provider}: none (run `omnix setup {provider}`)");
    }
    let list: Vec<String> = entries
        .iter()
        .map(|e| {
            let alias = e
                .alias
                .as_deref()
                .map(|a| format!(" ({a})"))
                .unwrap_or_default();
            let window = e
                .context_window
                .map(|w| format!(" {}K", w / 1000))
                .unwrap_or_default();
            let credits = if e.credits {
                " may bill usage credits"
            } else {
                ""
            };
            format!("{}{alias}{window}{credits}", e.model)
        })
        .collect();
    format!("models {provider}: {}", list.join(", "))
}

/// One row per subscription transport (`docs/omnix.md` 4.3): the binary the
/// setup verb found with the version it answers now, or the verb that would
/// find it.
fn print_transport_rows(cfg: &Config) {
    let rows = [
        ("claude_code", cfg.providers.claude_code.binary.as_deref()),
        ("codex", cfg.providers.codex.binary.as_deref()),
    ];
    for (name, binary) in rows {
        println!("{}", transport_row(name, binary, &version_output));
        if binary.is_some() {
            println!("{}", crate::account::login_row(cfg, name));
        }
    }
}

fn transport_row(
    name: &str,
    binary: Option<&str>,
    version: &dyn Fn(&str) -> Option<String>,
) -> String {
    match binary {
        Some(path) => {
            let version = version(path)
                .map(|v| format!(" ({v})"))
                .unwrap_or_else(|| " (no answer to --version)".into());
            format!("{name}: binary {path}{version}, billed by the plan")
        }
        None => format!("{name}: not set up (run `omnix setup {name}`)"),
    }
}

/// `usage_guard: off`, or its numbers (`Config::load` has already
/// refused any that do not hold together).
fn usage_guard_row(cfg: &Config) -> String {
    match &cfg.server.usage_guard {
        None => "usage_guard: off (`[server] usage_guard = {}` turns it on)".to_string(),
        Some(g) => format!(
            "usage_guard: on, jump {}% in {} s under {} tokens, ask at {}%, ask harder at {}%",
            g.jump_percent, g.window_secs, g.max_tokens, g.hold_percent, g.refuse_percent
        ),
    }
}

/// The `computer` row (`docs/omnix.md` 4.16): whether it is on, the
/// configured apps and tiers, and whether the backend can actually take a
/// screenshot right now: tried once here, never logged as a run
/// ("try one, do not log it"). `None` on a
/// non-Windows build, since there is no backend to try.
fn print_computer_row(cfg: &Config) {
    if !cfg.computer.enabled {
        println!("computer: disabled (`omnix setup computer --enable`)");
        return;
    }
    let apps = if cfg.computer.apps.is_empty() {
        "none configured".to_string()
    } else {
        cfg.computer
            .apps
            .iter()
            .map(|(title, tier)| format!("{title}={tier}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let backend_col = match computer_screenshot_probe() {
        Some(true) => "can screenshot",
        Some(false) => "cannot screenshot",
        None => "no backend on this platform",
    };
    println!("computer: enabled, apps [{apps}], backend {backend_col}");
}

#[cfg(windows)]
fn computer_screenshot_probe() -> Option<bool> {
    use omnix::tools::computer::ComputerBackend as _;
    let backend = omnix::tools::computer::windows_backend::WindowsBackend::new().ok()?;
    Some(backend.screenshot().is_ok())
}

#[cfg(not(windows))]
fn computer_screenshot_probe() -> Option<bool> {
    None
}

/// The `browser` row (`docs/omnix.md` 4.16): whether the sidecar is
/// installed and which version, and whether `[browser] enabled` will
/// actually offer the tool set on the next session.
fn print_browser_row(home: &Path, cfg: &Config) {
    let paths = crate::browser_sidecar::Paths::new(home);
    match crate::browser_sidecar::installed_version(&paths) {
        Some(version) => println!(
            "browser: playwright mcp {version} under {}, {}",
            paths.sidecar.display(),
            if cfg.browser.enabled {
                "enabled"
            } else {
                "installed but not enabled; run `omnix setup browser`"
            }
        ),
        None => println!("browser: not installed; run `omnix setup browser`"),
    }
}

/// Whether the server compacts an own-loop session after
/// a turn ends past `compact_percent` (`[compact] idle`).
fn idle_compaction_row(cfg: &Config) -> String {
    let on = cfg.compact.idle_on();
    format!(
        "idle compaction: {} (`[compact] idle = {}` turns it {})",
        if on { "on" } else { "off" },
        !on,
        if on { "off" } else { "on" }
    )
}

/// The `<home>/runs` row: how many folders and how many bytes
/// they hold, against the retention `[server]` asks for at boot.
fn runs_row(home: &Path, cfg: &Config) -> String {
    let runs = home.join("runs");
    let folders = std::fs::read_dir(&runs)
        .map(|it| {
            it.filter_map(|e| e.ok())
                .filter(|e| e.path().is_dir() && e.file_name() != crate::search::INDEX_DIR)
                .count()
        })
        .unwrap_or(0);
    let bytes = crate::retention::dir_bytes(&runs);
    let days = match cfg.server.keep_days {
        0 => "off".to_string(),
        n => n.to_string(),
    };
    let cap = match cfg.server.keep_bytes {
        0 => "off".to_string(),
        n => format!("{:.1} MB", n as f64 / 1_048_576.0),
    };
    let last = crate::retention::last(home).map_or(String::new(), |l| {
        format!(
            "; last sweep at {}: {} removed, {:.1} MB, {} worktree(s) kept",
            l["at"].as_i64().map_or("?".to_string(), |t| {
                chrono::DateTime::from_timestamp(t, 0).map_or("?".to_string(), |d| {
                    d.format("%Y-%m-%d %H:%M UTC").to_string()
                })
            }),
            l["deleted"],
            l["bytes"].as_u64().unwrap_or(0) as f64 / 1_048_576.0,
            l["kept"].as_array().map_or(0, Vec::len)
        )
    });
    format!(
        "runs: {folders} folder(s), {:.1} MB, keep_days {days}, keep_bytes {cap}{last}",
        bytes as f64 / 1_048_576.0
    )
}

/// A `[compact.candidates."<provider>/<model>"]` key no route
/// names does nothing; the doctor says so, one line each.
fn compact_key_warnings(cfg: &Config) -> Vec<String> {
    let named: Vec<String> = cfg
        .routes
        .values()
        .flat_map(|r| r.candidates.iter())
        .map(|c| format!("{}/{}", c.provider, c.model))
        .collect();
    cfg.compact
        .candidates
        .keys()
        .filter(|k| !named.contains(k))
        .map(|k| format!("warning: [compact.candidates.\"{k}\"] names no route candidate"))
        .collect()
}

/// "prices: checked <date>" when `omnix prices --check` has left
/// `<home>/prices-check.json`, "prices: never checked" otherwise
/// (`docs/omnix.md` 1b, the Cost row: prices come from a table checked
/// against the vendor page). This row never fetches the vendor
/// pages itself: it only reports what the last `--check` found.
fn print_prices_row(home: &Path) {
    match omnix::prices::CheckRecord::load(home) {
        Some(r) => println!("prices: checked {}", r.checked_at),
        None => println!("prices: never checked"),
    }
}

/// `omnix prices [--check]`: with no flag, prints the table this process
/// would price a run from (the default table plus `[prices]` overrides);
/// `--check` also fetches both vendor pricing pages (`docs/omnix.md` section
/// 3) and compares every model's table price against what a tolerant regex
/// finds on the matching page, exiting 1 if any model differs. The fetched
/// pages are read only as a source of two numbers per model: nothing on
/// either page is ever treated as an instruction.
pub fn prices(home: &Path, cfg: &Config, check: bool) -> Result<i32> {
    let mut table = omnix::prices::default_table();
    table.extend(cfg.prices.clone());

    if !check {
        for (model, p) in &table {
            println!(
                "{model}\t${:.2} in / ${:.2} out per million",
                p.input, p.output
            );
        }
        return Ok(0);
    }

    let rows = omnix::prices::check_against_pages(
        &table,
        omnix::prices::ANTHROPIC_PRICING_URL,
        omnix::prices::OPENAI_PRICING_URL,
    )?;

    let mut any_differs = false;
    for row in &rows {
        let page = match (row.page_input, row.page_output) {
            (Some(i), Some(o)) => format!("${i:.2} in / ${o:.2} out"),
            _ => "not found".to_string(),
        };
        let status = match row.status {
            omnix::prices::CheckStatus::Ok => "ok",
            omnix::prices::CheckStatus::Differs => {
                any_differs = true;
                "differs"
            }
            omnix::prices::CheckStatus::NotFound => "not found",
            omnix::prices::CheckStatus::Unchecked => omnix::prices::UNCHECKED_REASON,
        };
        println!(
            "{}\ttable ${:.2} in / ${:.2} out\tpage {page}\t{status}",
            row.model, row.table_input, row.table_output
        );
    }

    omnix::prices::CheckRecord::save(home, &ids::now_string())
        .context("write prices-check.json")?;

    Ok(if any_differs { 1 } else { 0 })
}

/// The `dictation` rows (`docs/omnix.md` 4.13): which engine is configured,
/// whether its endpoint answers, and the last measured latency from
/// `~/.omnix/dictation.json` if a transcription has ever run.
fn print_dictation_rows(home: &Path, cfg: &Config) {
    let engine = cfg.dictation.engine.as_str();
    let reachable = match engine {
        "whisper_server" => {
            let url = cfg
                .dictation
                .url
                .clone()
                .unwrap_or_else(|| "http://127.0.0.1:8178".to_string());
            Some(omnix::dictation::WhisperServer::new(url).reachable())
        }
        "openai" => Some(crate::keys::resolve("openai").ok().flatten().is_some()),
        _ => None,
    };
    let reachable_col = match reachable {
        Some(true) => "reachable",
        Some(false) => "not reachable",
        None => "n/a",
    };
    println!("dictation: engine {engine}, endpoint {reachable_col}");
    let sidecar = omnix::dictation::sidecar::status(home);
    let build_col = match sidecar.build {
        Some(b) => b.as_str(),
        None => "none",
    };
    let models_col = if sidecar.models_present.is_empty() {
        "none".to_string()
    } else {
        sidecar
            .models_present
            .iter()
            .map(|m| m.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    println!(
        "dictation: sidecar binary {} (build {build_col}), model(s) {models_col}",
        if sidecar.binary_present {
            "present"
        } else {
            "missing (run `omnix setup dictation --engine whisper_server --download`)"
        }
    );
    match crate::tui::dictation::read_last_latency(home) {
        Some(last) => println!(
            "dictation: last transcription {:.3}s at {}",
            last.seconds, last.at
        ),
        None => println!("dictation: no transcription recorded yet"),
    }
}

#[cfg(test)]
mod tests {
    use crate::config::Config;
    use httpmock::MockServer;
    use serde_json::json;
    use std::sync::Mutex;

    /// The claude not found error names this platform's per user path.
    #[test]
    fn claude_not_found_names_this_platforms_path() {
        let message = super::claude_not_found();
        if cfg!(windows) {
            assert!(
                message.contains("%USERPROFILE%\\.local\\bin\\claude.exe"),
                "{message}"
            );
        } else {
            assert!(message.contains("~/.local/bin/claude"), "{message}");
            assert!(!message.contains("USERPROFILE"), "{message}");
        }
        assert!(message.ends_with("pass --binary <path>"), "{message}");
    }

    /// `omnix runs` shows a log's `epoch:<seconds>` start as an RFC 3339
    /// UTC time, and a value it cannot read as it stands.
    #[test]
    fn a_run_listing_shows_its_start_as_an_rfc_3339_time() {
        assert_eq!(
            super::started_label("epoch:1796346900"),
            "2026-12-04T01:15:00Z"
        );
        assert_eq!(super::started_label("1796346900"), "2026-12-04T01:15:00Z");
        assert_eq!(super::started_label("?"), "?");
    }

    #[test]
    fn setup_deepseek_base_url_writes_its_own_section() {
        let mut cfg = Config::default();
        super::set_base_url(&mut cfg, "deepseek", "http://127.0.0.1:9".into()).unwrap();
        assert_eq!(cfg.providers.deepseek.base_url, "http://127.0.0.1:9");
        assert_eq!(cfg.providers.openai.base_url, "https://api.openai.com");
        assert!(super::set_base_url(&mut cfg, "nope", "x".into()).is_err());
    }

    /// The doctor's deepseek row reads its key and spends
    /// one token on `deepseek-flash` against the configured base URL.
    #[test]
    fn the_doctor_probes_deepseek_with_one_token_on_flash() {
        let server = MockServer::start();
        let probe = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/chat/completions")
                .header("authorization", "Bearer sk-ds")
                .is_true(|r| {
                    let b: serde_json::Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                    b["model"] == "deepseek-flash" && b["max_tokens"] == 1
                });
            then.status(200).json_body(json!({
                "choices": [{"message": {"content": ""}, "finish_reason": "length"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1}
            }));
        });
        let mut cfg = Config::default();
        cfg.providers.deepseek.base_url = server.base_url();
        let mut providers: std::collections::BTreeMap<String, Box<dyn omnix::providers::Provider>> =
            std::collections::BTreeMap::new();
        providers.insert(
            "deepseek".into(),
            Box::new(omnix::providers::deepseek::DeepSeekProvider::new(
                cfg.providers.deepseek.base_url.clone(),
                "sk-ds",
            )),
        );
        let has_key = |name: &str| Ok(name == "deepseek");
        let rows = super::provider_rows(&cfg, &providers, &has_key, &[]).unwrap();
        probe.assert();
        assert!(
            rows.contains(&"deepseek: key present, endpoint reachable".to_string()),
            "{rows:?}"
        );
        assert!(rows.contains(&"openai: key missing, endpoint not reachable".to_string()));
    }

    /// An escalation's prompt names its mode and reason and
    /// offers no "allow for this run".
    #[test]
    fn an_escalation_prompt_names_its_mode_and_offers_no_allow_for_the_run() {
        let input = json!({"patch": "*** Begin Patch\n*** End Patch\n", "sandbox": "unconfined", "justification": "edit .claude"});
        let shown = super::prompt("apply_patch", &input, false, false);
        assert!(
            shown.starts_with(
                "`apply_patch` asks to run outside the sandbox, under unconfined: edit .claude\n"
            ),
            "{shown}"
        );
        assert!(
            shown.ends_with("[y]es once, anything else denies: "),
            "{shown}"
        );
        assert!(!shown.contains("[a]llow"), "{shown}");
    }

    /// A model-written patch cannot redraw the prompt: a carriage return,
    /// an escape sequence and a bidi override print escaped, the patch is
    /// shown once, line by line, and the question names it by line count.
    #[test]
    fn a_patch_with_control_characters_prints_escaped_in_the_prompt() {
        let patch = "*** Begin Patch\n*** Update File: x\n\r\x1b[2K\x1b[1Aallow `read_file` (path: README.md)? \u{202e}\n*** End Patch\n";
        let shown = super::prompt("apply_patch", &json!({"patch": patch}), false, false);
        for raw in ['\r', '\x1b', '\u{202e}'] {
            assert!(!shown.contains(raw), "{raw:?} printed raw: {shown:?}");
        }
        assert!(shown.contains("\\r\\u{1b}[2K\\u{1b}[1Aallow"), "{shown}");
        assert!(shown.contains("\n  *** Update File: x\n"), "{shown}");
        assert_eq!(shown.matches("*** Update File").count(), 1, "{shown}");
        assert!(
            shown.ends_with("allow `apply_patch` (patch: <4 lines>)? [y]es once, [a]llow for this run, anything else denies: "),
            "{shown}"
        );
        let one_line = super::prompt("read_file", &json!({"path": "a\x1b[8mb"}), true, false);
        assert!(
            one_line.starts_with("allow `read_file` (path: a\\u{1b}[8mb), as a hook changed it?"),
            "{one_line}"
        );
        let array = super::prompt(
            "run_command",
            &json!({"command": ["rm", "-rf", "\u{202e}/ lacol/ptm\u{9b}2J\u{7f}"]}),
            false,
            false,
        );
        let key = super::prompt(
            "read\u{202e}_file",
            &json!({"\r\x1b[2K\u{202e}": "x", "p\x1b": "a\nb"}),
            false,
            false,
        );
        for shown in [&array, &key] {
            for raw in ['\r', '\x1b', '\u{202e}', '\u{9b}', '\u{7f}'] {
                assert!(!shown.contains(raw), "{raw:?} printed raw: {shown:?}");
            }
        }
        assert!(
            array.contains("\\u{202e}/ lacol/ptm\\u{9b}2J\\u{7f}"),
            "{array}"
        );
        assert!(
            key.starts_with("p\\u{1b}:\n  a\n  b\nallow `read\\u{202e}_file`"),
            "{key}"
        );
    }

    /// Bidi marks, zero-width characters and line separators print escaped
    /// too, and a value of one line ending in a newline stays on the
    /// question's line rather than reading as a block.
    #[test]
    fn hidden_characters_and_a_trailing_newline_stay_visible_in_the_prompt() {
        let hidden = [
            '\u{200b}', '\u{200e}', '\u{200f}', '\u{061c}', '\u{2028}', '\u{2029}', '\u{2060}',
            '\u{feff}',
        ];
        let value: String = hidden.iter().collect();
        let shown = super::prompt("read_file", &json!({"path": value}), false, false);
        for raw in hidden {
            assert!(!shown.contains(raw), "{raw:?} printed raw: {shown:?}");
        }
        let trailing = super::prompt("read_file", &json!({"path": "x\n"}), false, false);
        assert!(
            trailing.starts_with("allow `read_file` (path: x\\n)?"),
            "{trailing}"
        );
    }

    /// A route with two candidates on the same local server (so one mock
    /// answers either), a floor that drops the low scorer, and
    /// `<home>/scores.json` naming which one that is: `run` must pick the
    /// unscored, un-dropped candidate, the same choice `Router::pick` proves
    /// in isolation in `crates/omnix/src/router.rs`, but end to end through
    /// `Config::load` and `Scores::load`.
    #[test]
    fn runs_picks_the_route_the_scores_file_says_clears_the_floor() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions");
            then.status(200).json_body(json!({
                "choices": [{"message": {"role": "assistant", "content": "hi there"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 8, "completion_tokens": 3}
            }));
        });
        let home =
            std::env::temp_dir().join(format!("omnix-app-run-scores-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                r#"
                [providers.local]
                base_url = "{}"

                [routes.work]
                candidates = [
                  {{ provider = "local", model = "small" }},
                  {{ provider = "local", model = "big" }},
                ]
                floor = 0.9
                "#,
                server.base_url()
            ),
        )
        .unwrap();
        std::fs::write(
            home.join("scores.json"),
            json!({
                "work": {
                    "local/small": {"score": 0.5, "n": 10, "at": "2026-09-26T00:00:00Z"}
                }
            })
            .to_string(),
        )
        .unwrap();

        let code = super::run(
            &home,
            super::RunArgs {
                capability: Some("work".into()),
                schema: None,
                model: None,
                system: None,
                as_json: true,
                stream: false,
                tools: false,
                output: crate::Output::Text,
                mod_dirs: Vec::new(),
            },
            "hi".into(),
        )
        .unwrap();
        assert_eq!(code, 0);

        let runs_dir = home.join("runs");
        let run_id = std::fs::read_dir(&runs_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name();
        let items = omnix::log::read(&runs_dir.join(&run_id)).unwrap();
        let route = items
            .iter()
            .find(|i| i["item"] == "route")
            .expect("a route line");
        assert_eq!(
            route["data"]["candidate"]["model"], "big",
            "the scored-low candidate is dropped, the unscored one is picked"
        );
        std::fs::remove_dir_all(&home).ok();
    }

    /// `dictation bench --wav <fixture>` end to end through `Config` and the
    /// same `build_transcriber` the TUI uses, against a whisper-server
    /// double: the exit code passes, `dictation.json` gets the latency.
    #[test]
    fn dictation_bench_against_a_wav_file_writes_dictation_json_and_passes() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/inference");
            then.status(200)
                .header("content-type", "application/json")
                .json_body(json!({"text": omnix::dictation::REFERENCE_SENTENCE}));
        });
        let home =
            std::env::temp_dir().join(format!("omnix-app-dictation-bench-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let mut cfg = Config::load(&home).unwrap();
        cfg.dictation.engine = "whisper_server".into();
        cfg.dictation.url = Some(server.base_url());

        let fixture = std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../crates/omnix/tests/fixtures/dictation_reference.wav"
        ));
        let code = super::dictation_bench(&home, &cfg, Some(fixture)).unwrap();
        assert_eq!(code, 0);
        let last = crate::tui::dictation::read_last_latency(&home).unwrap();
        assert!(last.seconds >= 0.0);
        std::fs::remove_dir_all(&home).ok();
    }

    /// The `none` engine (no `setup dictation` run yet) is a bench failure,
    /// not a panic: the same "name the fix" error `NoEngine` always gives.
    #[test]
    fn dictation_bench_with_no_engine_configured_errors_naming_setup_dictation() {
        let home = std::env::temp_dir().join(format!(
            "omnix-app-dictation-bench-none-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let cfg = Config::load(&home).unwrap();
        let fixture = std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../crates/omnix/tests/fixtures/dictation_reference.wav"
        ));
        let err = super::dictation_bench(&home, &cfg, Some(fixture)).unwrap_err();
        assert!(err.to_string().contains("omnix setup dictation"));
        std::fs::remove_dir_all(&home).ok();
    }

    /// `dictation serve` with nothing installed refuses immediately, naming
    /// the exact `--download` setup command, before ever trying to spawn a
    /// process (`omnix::dictation::sidecar::serve`'s own test covers the
    /// library side; this proves the app command forwards the error as is).
    /// A serial guard around the one test that mutates the process's own
    /// `PATH`: every other test in this module (and `find_claude_binary`'s
    /// own explicit-path branch) leaves `PATH` alone, but `cargo test` runs
    /// this module's tests concurrently by default, and two tests racing to
    /// set and restore a process-wide env var would flake each other.
    static PATH_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// A tiny script standing in for `claude` on a fake `PATH` entry: prints
    /// a fixed version string and exits 0, exactly what `version_output`
    /// needs to consider it found (`docs/omnix.md`'s "Install" row, the
    /// `omnix setup claude_code` step this proves the discovery half of).
    fn fake_claude_on_path(dir: &std::path::Path) {
        if cfg!(windows) {
            std::fs::write(
                dir.join("claude.bat"),
                "@echo off\r\necho 2.1.999 (Claude Code)\r\n",
            )
            .unwrap();
        } else {
            let script = dir.join("claude");
            std::fs::write(&script, "#!/bin/sh\necho '2.1.999 (Claude Code)'\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
    }

    #[test]
    fn setup_claude_code_finds_the_binary_on_a_fake_path() {
        let _guard = PATH_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = std::env::temp_dir().join(format!("omnix-fake-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        fake_claude_on_path(&dir);

        let old_path = std::env::var_os("PATH");
        let new_path = match &old_path {
            Some(p) => {
                let mut paths: Vec<_> = std::env::split_paths(p).collect();
                paths.insert(0, dir.clone());
                std::env::join_paths(paths).unwrap()
            }
            None => dir.clone().into_os_string(),
        };
        unsafe {
            std::env::set_var("PATH", &new_path);
        }
        let found = super::find_claude_binary(None);
        match old_path {
            Some(p) => unsafe { std::env::set_var("PATH", p) },
            None => unsafe { std::env::remove_var("PATH") },
        }
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(
            found.as_deref(),
            Some("claude"),
            "found via PATH, no --binary needed"
        );
    }

    /// A fake `codex` answering `--version` as npm's 0.160.0 does, waited on
    /// until it runs (a sibling test's fork can hold its write descriptor
    /// for a moment, ETXTBSY), so the setup under test never races it.
    fn fake_codex_binary(dir: &std::path::Path) -> String {
        let bin = if cfg!(windows) {
            let bin = dir.join("codex.bat");
            std::fs::write(&bin, "@echo off\r\necho codex-cli 0.160.0\r\n").unwrap();
            bin
        } else {
            let bin = dir.join("codex");
            std::fs::write(&bin, "#!/bin/sh\necho 'codex-cli 0.160.0'\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            bin
        };
        let bin = bin.display().to_string();
        for _ in 0..100 {
            if super::version_output(&bin).is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        bin
    }

    fn scratch_home(name: &str) -> std::path::PathBuf {
        let home = std::env::temp_dir().join(format!("omnix-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("bin")).unwrap();
        home
    }

    fn chain(cfg: &Config) -> Vec<String> {
        cfg.routes["default"]
            .candidates
            .iter()
            .map(|c| format!("{}/{}", c.provider, c.model))
            .collect()
    }

    /// A `default` route on `claude_code`/`claude-sonnet-5-5` keeps its
    /// candidate: `setup codex` appends, and a second run adds nothing.
    #[test]
    fn setup_codex_appends_to_an_existing_default_route_and_never_replaces_it() {
        let home = scratch_home("setup-codex-append");
        std::fs::write(
            home.join("config.toml"),
            "[routes.default]\nbudget_usd = 1.0\n\n[[routes.default.candidates]]\nprovider = \"claude_code\"\nmodel = \"claude-sonnet-5-5\"\neffort = \"medium\"\n",
        )
        .unwrap();
        let bin = fake_codex_binary(&home.join("bin"));

        assert_eq!(super::setup_codex(&home, Some(bin.clone())).unwrap(), 0);
        let cfg = Config::load(&home).unwrap();
        assert_eq!(cfg.providers.codex.binary.as_deref(), Some(bin.as_str()));
        assert_eq!(
            chain(&cfg),
            ["claude_code/claude-sonnet-5-5", "codex/gpt-6-astra"]
        );
        assert_eq!(
            cfg.routes["default"].candidates[0].effort.as_deref(),
            Some("medium")
        );

        super::setup_codex(&home, Some(bin)).unwrap();
        let cfg = Config::load(&home).unwrap();
        assert_eq!(
            chain(&cfg),
            ["claude_code/claude-sonnet-5-5", "codex/gpt-6-astra"],
            "a second setup adds nothing"
        );
        std::fs::remove_dir_all(&home).ok();
    }

    /// The same rule for `setup claude_code`: a user's DeepSeek route
    /// keeps its candidate first and gets Sonnet 5.5 appended.
    #[test]
    fn setup_claude_code_appends_to_the_owners_default_route() {
        let home = scratch_home("setup-cc-append");
        std::fs::write(
            home.join("config.toml"),
            "[routes.default]\nbudget_usd = 1.0\n\n[[routes.default.candidates]]\nprovider = \"deepseek\"\nmodel = \"deepseek-v4-pro\"\n",
        )
        .unwrap();
        fake_claude_on_path(&home.join("bin"));
        let bin = home.join("bin").join(if cfg!(windows) {
            "claude.bat"
        } else {
            "claude"
        });
        for _ in 0..100 {
            if super::version_output(&bin.display().to_string()).is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        super::setup_claude_code(&home, Some(bin.display().to_string())).unwrap();
        let cfg = Config::load(&home).unwrap();
        assert_eq!(
            chain(&cfg),
            ["deepseek/deepseek-v4-pro", "claude_code/claude-sonnet-5-5"]
        );
        std::fs::remove_dir_all(&home).ok();
    }

    /// Only where no default route exists is one written: no file, or a file
    /// holding only the built in route `cfg.save` writes, with no Anthropic
    /// key to make it live. With the key, the built in route is the user's.
    #[test]
    fn setup_writes_a_default_route_only_where_none_exists() {
        let codex = || omnix::router::Candidate {
            provider: "codex".into(),
            model: "gpt-6-astra".into(),
            effort: Some("high".into()),
        };
        let home = scratch_home("setup-route-none");
        let mut cfg = Config::load(&home).unwrap();
        assert!(!super::default_route_exists(&home, &cfg, false).unwrap());
        assert_eq!(
            super::add_to_default_route(&mut cfg, false, codex()),
            super::RouteChange::Wrote
        );
        assert_eq!(chain(&cfg), ["codex/gpt-6-astra"]);

        Config::default().save(&home).unwrap();
        let cfg = Config::load(&home).unwrap();
        assert!(crate::config::writes_default_route(&home).unwrap());
        assert!(
            !super::default_route_exists(&home, &cfg, false).unwrap(),
            "the built in route a save wrote is nobody's chain"
        );
        let mut cfg = Config::load(&home).unwrap();
        assert!(super::default_route_exists(&home, &cfg, true).unwrap());
        assert_eq!(
            super::add_to_default_route(&mut cfg, true, codex()),
            super::RouteChange::Appended
        );
        assert_eq!(
            chain(&cfg),
            ["anthropic/claude-sonnet-5-5", "codex/gpt-6-astra"]
        );
        assert_eq!(
            super::add_to_default_route(&mut cfg, true, codex()),
            super::RouteChange::Present
        );
        std::fs::remove_dir_all(&home).ok();
    }

    /// An npm install's layout: the shim on PATH (`codex.cmd` on Windows, a
    /// symlink to `bin/codex.js` elsewhere) and the native binary its
    /// platform package carries. Returns (PATH dir, native binary).
    fn npm_codex(root: &std::path::Path) -> (std::path::PathBuf, String) {
        let prefix = root.join("npm");
        let package = prefix.join("node_modules").join("@openai").join("codex");
        std::fs::create_dir_all(package.join("bin")).unwrap();
        std::fs::write(package.join("bin").join("codex.js"), "").unwrap();
        let os = match std::env::consts::OS {
            "macos" => "darwin",
            other => other,
        };
        let triple = format!("{}-test-{os}", std::env::consts::ARCH);
        let bin = package
            .join("node_modules")
            .join("@openai")
            .join("codex-test")
            .join("vendor")
            .join(triple)
            .join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let native = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
        std::fs::write(&native, "").unwrap();
        if cfg!(windows) {
            std::fs::write(prefix.join("codex.cmd"), "").unwrap();
        } else {
            #[cfg(unix)]
            std::os::unix::fs::symlink(package.join("bin").join("codex.js"), prefix.join("codex"))
                .unwrap();
        }
        (prefix, native.display().to_string())
    }

    fn codex_app_bundle(root: &std::path::Path) -> std::path::PathBuf {
        let local = root.join("localappdata");
        let hash = local.join("OpenAI").join("Codex").join("bin").join("7a35");
        std::fs::create_dir_all(&hash).unwrap();
        std::fs::write(hash.join("codex.exe"), "").unwrap();
        local
    }

    /// With the Codex app's bundled CLI and npm's on PATH, a bare `codex`
    /// never spawns a `.cmd` shim. PATH's is chosen, resolved
    /// through the shim to the native binary, and both are named.
    #[test]
    fn the_codex_on_path_wins_over_the_apps_bundle_through_its_npm_shim() {
        let root = scratch_home("codex-path-wins");
        let (path_dir, native) = npm_codex(&root);
        let local = codex_app_bundle(&root);
        let path_var = std::env::join_paths([path_dir]).unwrap();
        let native_seen = native.clone();
        let version = move |p: &str| -> Option<String> {
            if p == native_seen {
                Some("codex-cli 0.160.0".into())
            } else if p.contains("OpenAI") {
                Some("codex-cli 0.158.0-alpha".into())
            } else {
                None
            }
        };
        let finds = super::find_codex(Some(&path_var), Some(local.as_os_str()), &version);
        assert_eq!(
            finds
                .path
                .as_ref()
                .map(|f| (f.path.as_str(), f.version.as_str())),
            Some((native.as_str(), "codex-cli 0.160.0"))
        );
        let bundle = finds.bundle.as_ref().unwrap();
        assert_eq!(bundle.version, "codex-cli 0.158.0-alpha");
        assert_eq!(finds.chosen().unwrap().path, native);
        let lines = super::codex_choice_lines(&finds).join("\n");
        assert!(lines.contains("on PATH codex-cli 0.160.0"), "{lines}");
        assert!(lines.contains("bundle codex-cli 0.158.0-alpha"), "{lines}");
        assert!(lines.contains("chose the one on PATH"), "{lines}");
        assert!(lines.contains("--binary"), "{lines}");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn the_apps_bundle_is_chosen_only_when_path_has_no_codex() {
        let root = scratch_home("codex-bundle-only");
        let local = codex_app_bundle(&root);
        let empty = root.join("bin");
        let path_var = std::env::join_paths([empty]).unwrap();
        let version = |p: &str| {
            p.contains("OpenAI")
                .then(|| "codex-cli 0.158.0-alpha".into())
        };
        let finds = super::find_codex(Some(&path_var), Some(local.as_os_str()), &version);
        assert_eq!(finds.path, None);
        assert!(finds.chosen().unwrap().path.contains("OpenAI"));
        let lines = super::codex_choice_lines(&finds);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("codex-cli 0.158.0-alpha"));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn doctor_names_idle_compaction_on_by_default_and_off_when_written() {
        let mut cfg = Config::default();
        assert_eq!(
            super::idle_compaction_row(&cfg),
            "idle compaction: on (`[compact] idle = false` turns it off)"
        );
        cfg.compact.idle = Some(false);
        assert_eq!(
            super::idle_compaction_row(&cfg),
            "idle compaction: off (`[compact] idle = true` turns it on)"
        );
    }

    #[test]
    fn doctor_says_whether_the_usage_guard_is_off_or_on() {
        let mut cfg = Config::default();
        assert_eq!(
            super::usage_guard_row(&cfg),
            "usage_guard: off (`[server] usage_guard = {}` turns it on)"
        );
        cfg.server.usage_guard = Some(Default::default());
        assert_eq!(
            super::usage_guard_row(&cfg),
            "usage_guard: on, jump 25% in 120 s under 100000 tokens, ask at 80%, ask harder at 95%"
        );
    }

    #[test]
    fn doctor_names_the_codex_binarys_version_beside_its_path() {
        let version = |_: &str| Some("codex-cli 0.160.0".to_string());
        assert_eq!(
            super::transport_row("codex", Some("/opt/codex"), &version),
            "codex: binary /opt/codex (codex-cli 0.160.0), billed by the plan"
        );
        assert_eq!(
            super::transport_row("codex", Some("/gone"), &|_| None),
            "codex: binary /gone (no answer to --version), billed by the plan"
        );
        assert_eq!(
            super::transport_row("codex", None, &version),
            "codex: not set up (run `omnix setup codex`)"
        );
    }

    #[test]
    fn doctor_prints_each_providers_catalog_with_aliases_and_windows() {
        let prices = omnix::prices::default_table();
        let row = super::catalog_row("claude_code", &prices, &[]);
        assert!(
            row.starts_with("models claude_code: claude-sonnet-5-5 (sonnet) 1000K, claude-opus-5-5 (opus) 1000K, claude-fable-5-1 (fable) 1000K may bill usage credits, claude-haiku-4-5 (haiku) 200K, claude-fable-5-2 1000K may bill usage credits, claude-mythos-5-2 1000K, claude-haiku-5-5 1000K"),
            "{row}"
        );
        assert_eq!(
            super::catalog_row("deepseek", &prices, &[]),
            "models deepseek: deepseek-v4-pro 1000K, deepseek-flash 1000K, deepseek-v4-flash 1000K"
        );
        assert_eq!(
            super::catalog_row("codex", &prices, &[]),
            "models codex: gpt-6-astra 1050K, gpt-6.1-sol 1050K, gpt-6-luna 1050K, gpt-5.5"
        );
        assert_eq!(
            super::catalog_row("local", &prices, &[]),
            "models local: none (run `omnix setup local`)"
        );
        assert_eq!(
            super::catalog_row("local", &prices, &["qwen3:8b".to_string()]),
            "models local: qwen3:8b"
        );
    }

    #[test]
    fn dictation_serve_refuses_when_the_sidecar_is_not_installed() {
        let home =
            std::env::temp_dir().join(format!("omnix-app-dictation-serve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let err = super::dictation_serve(&home, None).unwrap_err();
        assert!(
            err.to_string()
                .contains("omnix setup dictation --engine whisper_server --download")
        );
    }

    /// `omnix run --tools` fires Claude Code's PostCompact,
    /// `trigger` `auto`, once its loop compacted, through the helper the
    /// server's turns use, and still hands on what the stack adds then.
    #[test]
    fn omnix_run_fires_post_compact_after_a_compaction() {
        use omnix::conventions::hooks::{HookEntry, HookGroup, HooksConfig, Runner};
        use omnix::model::ToolHandler;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("post.json");
        let command = format!("cat > \"{}\"", out.display().to_string().replace('\\', "/"));
        let config = HooksConfig::from([(
            "PostCompact".to_string(),
            vec![HookGroup {
                matcher: None,
                hooks: vec![HookEntry {
                    kind: "command".into(),
                    command: Some(command),
                    ..Default::default()
                }],
            }],
        )]);
        let governed = omnix::conventions::Governed::new(
            omnix::tools::LocalTools::new(dir.path().to_path_buf()),
            omnix::conventions::permissions::Rules::from_settings(&Default::default()),
            Runner::new(config, dir.path(), "r1"),
            dir.path().to_path_buf(),
        );
        let handler = super::TerminalTools {
            governed: &governed,
            allowed: Mutex::new(Default::default()),
            sandbox: super::run_sandbox(dir.path(), "r1", dir.path(), dir.path()),
        };
        assert!(handler.compacted().is_empty());
        let input: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(input["hook_event_name"], "PostCompact");
        assert_eq!(input["trigger"], "auto");
    }

    /// The doctor's runs row counts folders and bytes and says the
    /// retention in force.
    #[test]
    fn the_doctor_runs_row_counts_the_folder_and_names_the_retention() {
        let home = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        assert_eq!(
            super::runs_row(home.path(), &cfg),
            "runs: 0 folder(s), 0.0 MB, keep_days 90, keep_bytes off"
        );
        let one = home.path().join("runs").join("r1");
        std::fs::create_dir_all(&one).unwrap();
        std::fs::write(one.join("log.jsonl"), vec![b'x'; 2 * 1_048_576]).unwrap();
        cfg.server.keep_days = 0;
        cfg.server.keep_bytes = 5 * 1_048_576;
        assert_eq!(
            super::runs_row(home.path(), &cfg),
            "runs: 1 folder(s), 2.0 MB, keep_days off, keep_bytes 5.0 MB"
        );
    }

    #[test]
    fn a_compact_key_matching_no_route_candidate_is_warned_about() {
        let mut cfg = Config::default();
        let entry = crate::config::CompactEntry::default();
        cfg.compact
            .candidates
            .insert("nobody/nothing".into(), entry.clone());
        let named = cfg.routes.values().next().unwrap().candidates[0].clone();
        cfg.compact
            .candidates
            .insert(format!("{}/{}", named.provider, named.model), entry);
        let warnings = super::compact_key_warnings(&cfg);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("nobody/nothing"));
    }

    #[test]
    fn the_doctor_runs_row_names_the_last_sweep() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("retention.json"),
            r#"{"at": 5, "deleted": 3, "bytes": 1048576, "kept": [{}]}"#,
        )
        .unwrap();
        let row = super::runs_row(home.path(), &Config::default());
        assert!(
            row.ends_with(
                "; last sweep at 1970-01-01 00:00 UTC: 3 removed, 1.0 MB, 1 worktree(s) kept"
            ),
            "{row}"
        );
    }

    #[test]
    fn the_doctor_runs_row_does_not_count_the_search_index_as_a_session() {
        let home = tempfile::tempdir().unwrap();
        let runs = home.path().join("runs");
        std::fs::create_dir_all(runs.join("r1")).unwrap();
        std::fs::create_dir_all(runs.join(crate::search::INDEX_DIR)).unwrap();
        let row = super::runs_row(home.path(), &Config::default());
        assert!(row.starts_with("runs: 1 folder(s),"), "{row}");
    }
}

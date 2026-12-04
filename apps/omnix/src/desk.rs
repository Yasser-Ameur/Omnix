//! The routes the desktop's Settings page reads (`docs/omnix.md` 4.10): `GET
//! /doctor`, `POST /doctor/probe`, `POST /setup/key`, `POST /setup/dictation`,
//! `POST /dictation/test`, `GET /settings?cwd=` and `GET /docs`. Each answers
//! `(status, body)`, which `serve.rs` sends; the blocking ones (a CLI asked for
//! its login, a probe, a download, a recording) run off the async runtime
//! there.

use std::path::Path;

use omnix::conventions::hooks::{self, HooksConfig, ProjectHooks};
use omnix::conventions::permissions::Rules;
use omnix::conventions::settings::{self, Settings};
use serde_json::{Value, json};

use crate::config::Config;

/// A route's status and JSON body.
pub type Answer = (u16, Value);

fn refuse(status: u16, error: impl Into<String>) -> Answer {
    (status, json!({ "error": error.into() }))
}

/// The desktop's own doc, as this binary was built with it (`GET /docs`),
/// gzipped by `build.rs`.
const DOCS_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/omnix-desktop.md.gz"));

pub fn docs() -> Answer {
    let markdown = String::from_utf8_lossy(&gunzip(DOCS_GZ)).into_owned();
    (200, json!({ "markdown": markdown }))
}

/// Inflates a file `build.rs` embedded gzipped. Those bytes were made by
/// this build, so a failure is a broken build, not a request's error.
pub(crate) fn gunzip(bytes: &[u8]) -> Vec<u8> {
    use std::io::Read;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(bytes)
        .read_to_end(&mut out)
        .expect("an embedded file inflates");
    out
}

/// The providers `GET /doctor` reports on, in `omnix doctor`'s order.
const DOCTOR_PROVIDERS: [&str; 6] = [
    "anthropic",
    "openai",
    "deepseek",
    "local",
    "claude_code",
    "codex",
];

/// `GET /doctor`: the config as it stands now (a setup since boot counts),
/// each provider's key or CLI, and the dictation engine.
pub fn doctor(home: &Path, registered: &[String]) -> Answer {
    let cfg = match Config::load(home) {
        Ok(cfg) => cfg,
        Err(e) => return refuse(500, format!("could not read the config: {e}")),
    };
    let has_key = |id: &str| crate::keys::resolve(id).ok().flatten().is_some();
    // Both CLIs at once: each may take seconds to say how it is signed in.
    let logins: Vec<(&str, bool)> = std::thread::scope(|scope| {
        let asks: Vec<_> = ["claude_code", "codex"]
            .into_iter()
            .filter(|id| cli_binary(&cfg, id).is_some())
            .map(|id| (id, scope.spawn(|| crate::account::logged_in(&cfg, id))))
            .collect();
        asks.into_iter()
            .map(|(id, ask)| (id, ask.join().unwrap_or(false)))
            .collect()
    });
    let logged_in = |id: &str| logins.iter().any(|(i, yes)| *i == id && *yes);
    (
        200,
        json!({
            "providers": providers(&cfg, registered, &has_key, &logged_in),
            "dictation": dictation(home, &cfg, has_key("openai")),
            // The idle compaction switch in force.
            "compact": {"idle": cfg.compact.idle_on()},
        }),
    )
}

/// `POST /settings/compact {idle}`: writes
/// `[compact] idle` into `<home>/config.toml`, every other key
/// kept; 400 for a body that is no object or an `idle` that is no boolean.
pub fn set_compact(home: &Path, body: &[u8]) -> Answer {
    let body = match body_of(body) {
        Ok(b) => b,
        Err(answer) => return answer,
    };
    let Some(idle) = body["idle"].as_bool() else {
        return refuse(400, "idle must be true or false");
    };
    let _config = crate::account::config_lock();
    match crate::config::write_idle_compact(home, idle) {
        Ok(()) => (200, json!({"idle": idle})),
        Err(e) if e.downcast_ref::<crate::config::NotATable>().is_some() => {
            refuse(400, format!("{e}"))
        }
        Err(e) => refuse(500, format!("could not write the config: {e:#}")),
    }
}

fn cli_binary<'a>(cfg: &'a Config, id: &str) -> Option<&'a str> {
    match id {
        "claude_code" => cfg.providers.claude_code.binary.as_deref(),
        "codex" => cfg.providers.codex.binary.as_deref(),
        _ => None,
    }
}

fn providers(
    cfg: &Config,
    registered: &[String],
    has_key: &dyn Fn(&str) -> bool,
    logged_in: &dyn Fn(&str) -> bool,
) -> Vec<Value> {
    DOCTOR_PROVIDERS
        .iter()
        .map(|&id| {
            let mut row = json!({"id": id, "registered": registered.iter().any(|r| r == id)});
            match id {
                "anthropic" | "openai" | "deepseek" => {
                    let present = has_key(id);
                    row["kind"] = json!("api");
                    row["key"] = json!(if present { "present" } else { "missing" });
                    row["base_url"] = json!(match id {
                        "anthropic" => &cfg.providers.anthropic.base_url,
                        "openai" => &cfg.providers.openai.base_url,
                        _ => &cfg.providers.deepseek.base_url,
                    });
                    if !present {
                        row["fix"] = json!(format!("store a key here or run omnix setup {id}"));
                    }
                }
                "local" => {
                    row["kind"] = json!("local");
                    row["key"] = json!("n/a");
                    row["base_url"] = json!(cfg.providers.local.base_url);
                }
                _ => {
                    let cli = if id == "codex" { "codex" } else { "claude" };
                    row["kind"] = json!("plan");
                    match cli_binary(cfg, id) {
                        Some(binary) => {
                            let yes = logged_in(id);
                            row["binary"] = json!(binary);
                            row["logged_in"] = json!(yes);
                            if !yes {
                                row["fix"] = json!(format!("run {cli} login in a terminal"));
                            }
                        }
                        None => {
                            row["binary"] = Value::Null;
                            row["logged_in"] = Value::Null;
                            row["fix"] = json!(format!("run omnix setup {id}"));
                        }
                    }
                }
            }
            row
        })
        .collect()
}

fn dictation(home: &Path, cfg: &Config, openai_key: bool) -> Value {
    let engine = cfg.dictation.engine.as_str();
    let reachable = match engine {
        "whisper_server" => {
            let url = cfg
                .dictation
                .url
                .clone()
                .unwrap_or_else(|| "http://127.0.0.1:8178".to_string());
            json!(omnix::dictation::WhisperServer::new(url).reachable())
        }
        "openai" => json!(openai_key),
        _ => Value::Null,
    };
    let sidecar = omnix::dictation::sidecar::status(home);
    let last = crate::tui::dictation::read_last_latency(home)
        .map(|l| json!({"seconds": l.seconds, "at": l.at}));
    json!({
        "engine": engine,
        "url": cfg.dictation.url,
        "reachable": reachable,
        "sidecar": {
            "binary": sidecar.binary_present,
            "build": sidecar.build.map(|b| b.as_str()),
            "models": sidecar.models_present.iter().map(|m| m.as_str()).collect::<Vec<_>>(),
        },
        "last": last,
    })
}

fn body_of(body: &[u8]) -> Result<Value, Answer> {
    match serde_json::from_slice::<Value>(body) {
        Ok(v) if v.is_object() => Ok(v),
        _ => Err(refuse(400, "bad json")),
    }
}

fn text<'a>(body: &'a Value, key: &str) -> Option<&'a str> {
    body.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// The providers a key may be stored for or a probe spent on: the three
/// HTTP ones; a CLI signs in through its own `login`.
const KEYED: [&str; 4] = ["anthropic", "openai", "deepseek", "local"];

/// `POST /doctor/probe {provider}`: one capped completion through a
/// provider built from the config and keyring as they stand now.
pub fn probe(home: &Path, body: &[u8]) -> Answer {
    let body = match body_of(body) {
        Ok(b) => b,
        Err(answer) => return answer,
    };
    let Some(id) = text(&body, "provider").filter(|id| KEYED.contains(id)) else {
        return refuse(400, "provider must be anthropic, openai, deepseek or local");
    };
    let reachable = Config::load(home)
        .ok()
        .and_then(|cfg| {
            let built = crate::registry::build(&cfg).ok()?;
            let provider = built.get(id)?;
            let model =
                crate::probe::cheapest_model(id, &cfg, &crate::probe::cached_local_models(home))?;
            Some(crate::probe::probe(provider.as_ref(), &model))
        })
        .unwrap_or(false);
    (200, json!({"provider": id, "reachable": reachable}))
}

/// `POST /setup/key {provider, key}`: the key goes to `store` (the OS
/// keyring, `keys::store`) and nowhere else; no answer names it.
pub fn setup_key(
    body: &[u8],
    registered: &[String],
    store: &dyn Fn(&str, &str) -> anyhow::Result<()>,
) -> Answer {
    let body = match body_of(body) {
        Ok(b) => b,
        Err(answer) => return answer,
    };
    let Some(id) = text(&body, "provider").filter(|id| KEYED.contains(id)) else {
        return refuse(400, "provider must be anthropic, openai, deepseek or local");
    };
    let Some(key) = text(&body, "key") else {
        return refuse(400, "key is required");
    };
    match store(id, key) {
        Ok(()) => {
            // Masked in command output from this moment, no restart.
            crate::registry::remember_secret(key);
            (
                200,
                json!({"provider": id, "stored": true, "registered": registered.iter().any(|r| r == id)}),
            )
        }
        // The keyring's own error never carries the secret it was handed,
        // but the key is cut out anyway, so no future error type can echo it.
        Err(e) => refuse(
            500,
            format!(
                "could not store the key: {}",
                e.to_string().replace(key, "<key>")
            ),
        ),
    }
}

const ENGINES: [&str; 3] = ["whisper_server", "openai", "none"];

/// `POST /setup/dictation {engine, url?, download?, gpu?, model?}`.
pub fn setup_dictation(home: &Path, body: &[u8]) -> Answer {
    let body = match body_of(body) {
        Ok(b) => b,
        Err(answer) => return answer,
    };
    let Some(engine) = text(&body, "engine").filter(|e| ENGINES.contains(e)) else {
        return refuse(400, "engine must be whisper_server, openai or none");
    };
    let model = text(&body, "model").map(str::to_string);
    if let Some(m) = &model
        && let Err(e) = omnix::dictation::sidecar::Model::parse(m)
    {
        return refuse(400, e.to_string());
    }
    let url = text(&body, "url").map(str::to_string);
    let flag = |key: &str| body.get(key).and_then(Value::as_bool).unwrap_or(false);
    match crate::commands::apply_dictation(
        home,
        engine,
        url.clone(),
        flag("download"),
        flag("gpu"),
        model,
        false,
    ) {
        Ok(installed) => {
            let mut answer = json!({"engine": engine, "url": url});
            if let Some(report) = installed {
                answer["installed"] = json!(report);
            }
            (200, answer)
        }
        Err(e) => refuse(500, format!("could not set up dictation: {e:#}")),
    }
}

/// How long `POST /dictation/test` records when the body names no length.
const TEST_SECONDS: u64 = 3;

/// The recording length `POST /dictation/test` asks for, 1 to 10 seconds.
fn test_seconds(body: &[u8]) -> Result<u64, Answer> {
    let body = if body.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        body_of(body)?
    };
    match body.get("seconds") {
        None | Some(Value::Null) => Ok(TEST_SECONDS),
        Some(v) => v
            .as_u64()
            .filter(|s| (1..=10).contains(s))
            .ok_or_else(|| refuse(400, "seconds must be a whole number from 1 to 10")),
    }
}

/// `POST /dictation/test {seconds?}`: records from the default microphone,
/// then transcribes through the configured engine, as push to talk does.
pub fn dictation_test(home: &Path, body: &[u8]) -> Answer {
    let seconds = match test_seconds(body) {
        Ok(s) => s,
        Err(answer) => return answer,
    };
    record_and_transcribe(home, seconds)
}

#[cfg(feature = "mic")]
fn record_and_transcribe(home: &Path, seconds: u64) -> Answer {
    let cfg = match Config::load(home) {
        Ok(cfg) => cfg,
        Err(e) => return refuse(500, format!("could not read the config: {e}")),
    };
    let mut controller = crate::tui::dictation::DictationController::from_config(&cfg);
    controller.start();
    std::thread::sleep(std::time::Duration::from_secs(seconds));
    match controller.stop_and_transcribe() {
        Ok(heard) => {
            let _ = crate::tui::dictation::record_latency(home, heard.seconds);
            (
                200,
                json!({"text": heard.text, "latency_secs": heard.seconds}),
            )
        }
        Err(e) => refuse(502, format!("{e:#}")),
    }
}

#[cfg(not(feature = "mic"))]
fn record_and_transcribe(_home: &Path, _seconds: u64) -> Answer {
    refuse(
        501,
        "this omnix was built without the mic feature, so it cannot record",
    )
}

/// `GET /trust?cwd=`'s answer for `cwd`'s project hooks, also
/// `GET /settings`' `project`.
pub fn project_trust(omnix_home: &Path, project: Option<&ProjectHooks>, cwd: &Path) -> Value {
    match project {
        Some(project) => json!({
            "root": project.root,
            "hooks_hash": project.hash,
            "hooks": project.hooks,
            "trusted": hooks::is_trusted(omnix_home, project),
        }),
        None => {
            json!({"root": cwd.display().to_string(), "hooks_hash": null, "hooks": [], "trusted": true})
        }
    }
}

/// `GET /settings?cwd=`: each settings file the loader reads for a session
/// in `cwd`, what it sets, and whether its hooks run there.
pub fn settings_levels(cwd: &Path, user_home: &Path, omnix_home: &Path, managed: &Path) -> Answer {
    let loaded = settings::load_with_managed(cwd, user_home, managed);
    let project = hooks::project_hooks(&loaded, cwd, user_home);
    let trusted = project
        .as_ref()
        .is_none_or(|p| hooks::is_trusted(omnix_home, p));
    let levels: Vec<Value> = settings::files(cwd, user_home, managed)
        .into_iter()
        .map(|(path, scope)| level(&path, scope, &loaded, trusted, cwd, user_home))
        .collect();
    (
        200,
        json!({
            "levels": levels,
            "mode": Rules::from_settings(&loaded.permissions).mode(),
            "disable_all_hooks": loaded.disable_all_hooks,
            "allow_managed_hooks_only": loaded.allow_managed_hooks_only,
            "errors": loaded.errors,
            "notices": loaded.notices,
            "project": project_trust(omnix_home, project.as_ref(), cwd),
        }),
    )
}

fn level(
    path: &Path,
    scope: &str,
    loaded: &Settings,
    trusted: bool,
    cwd: &Path,
    home: &Path,
) -> Value {
    let mut row = json!({
        "scope": scope,
        "path": path.display().to_string(),
        "exists": path.is_file(),
        "permissions": {"allow": [], "ask": [], "deny": [], "additionalDirectories": []},
        "hooks": [],
        "runs": false,
    });
    let prefix = format!("{}: ", path.display());
    if let Some(error) = loaded.errors.iter().find_map(|e| e.strip_prefix(&prefix)) {
        row["error"] = json!(error);
    }
    let Some(obj) = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(Value::is_object)
    else {
        return row;
    };
    if let Some(p) = obj.get("permissions").filter(|p| p.is_object()) {
        for key in ["allow", "ask", "deny", "additionalDirectories"] {
            if let Some(list) = p.get(key).filter(|l| l.is_array()) {
                row["permissions"][key] = list.clone();
            }
        }
        if let Some(mode) = p.get("defaultMode").and_then(Value::as_str) {
            row["permissions"]["defaultMode"] = json!(mode);
        }
    }
    let config: HooksConfig = obj
        .get("hooks")
        .and_then(|h| serde_json::from_value(h.clone()).ok())
        .unwrap_or_default();
    let listed = hook_rows(&config);
    let needs_trust =
        scope == "local" || (scope == "project" && cwd.join(".claude") != home.join(".claude"));
    row["runs"] = json!(
        !listed.is_empty()
            && loaded.hook_levels.iter().any(|l| l.scope == scope)
            && (trusted || !needs_trust)
    );
    row["hooks"] = json!(listed);
    row
}

fn hook_rows(config: &HooksConfig) -> Vec<Value> {
    let mut rows = Vec::new();
    for (event, groups) in config {
        for group in groups {
            for entry in &group.hooks {
                let mut row = json!({"event": event, "matcher": group.matcher, "type": entry.kind});
                for (key, value) in [
                    ("command", &entry.command),
                    ("url", &entry.url),
                    ("prompt", &entry.prompt),
                ] {
                    if let Some(v) = value {
                        row[key] = json!(v);
                    }
                }
                rows.push(row);
            }
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A key stored through `POST /setup/key` is masked in command
    /// output from that moment, with no restart and no new registry build.
    #[test]
    fn a_key_stored_through_setup_is_masked_without_a_restart() {
        let _one = crate::registry::TEST_SECRETS
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::registry::install_masking(&Config::default());
        let body = json!({"provider": "deepseek", "key": "sk-ds-setup-0042"}).to_string();
        assert!(!omnix::process::secret_values().contains(&"sk-ds-setup-0042".to_string()));
        let failing = |_: &str, _: &str| Err(anyhow::anyhow!("no keyring"));
        assert_eq!(setup_key(body.as_bytes(), &[], &failing).0, 500);
        assert!(!omnix::process::secret_values().contains(&"sk-ds-setup-0042".to_string()));
        assert_eq!(setup_key(body.as_bytes(), &[], &|_, _| Ok(())).0, 200);
        assert!(omnix::process::secret_values().contains(&"sk-ds-setup-0042".to_string()));
    }
    fn write(path: &Path, value: Value) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, value.to_string()).unwrap();
    }

    #[test]
    fn the_compact_switch_writes_the_key_and_the_doctor_reads_it_back() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(doctor(home.path(), &[]).1["compact"], json!({"idle": true}));
        assert_eq!(
            set_compact(home.path(), br#"{"idle": false}"#),
            (200, json!({"idle": false}))
        );
        assert_eq!(
            doctor(home.path(), &[]).1["compact"],
            json!({"idle": false})
        );
        assert_eq!(
            set_compact(home.path(), br#"{"idle": true}"#),
            (200, json!({"idle": true}))
        );
        assert_eq!(doctor(home.path(), &[]).1["compact"], json!({"idle": true}));
    }

    #[test]
    fn the_compact_switch_is_a_400_over_a_key_that_is_not_a_table() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("config.toml"), "compact = 1\n").unwrap();
        let (status, body) = set_compact(home.path(), br#"{"idle": false}"#);
        assert_eq!(status, 400, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("compact"),
            "{body}"
        );
    }

    #[test]
    fn the_compact_switch_refuses_a_body_with_no_boolean_and_is_the_desktops() {
        let home = tempfile::tempdir().unwrap();
        for body in [
            &b"not json"[..],
            b"[]",
            b"{}",
            br#"{"idle": "no"}"#,
            br#"{"idle": 1}"#,
        ] {
            assert_eq!(set_compact(home.path(), body).0, 400, "{body:?}");
        }
        assert!(!home.path().join("config.toml").exists());
        assert_eq!(
            crate::remote::need("POST", &["settings", "compact"]),
            crate::remote::Need::Loopback
        );
    }

    #[test]
    fn the_doctor_names_a_missing_key_and_a_cli_not_set_up_with_the_fix() {
        let cfg = Config::default();
        let rows = providers(&cfg, &["local".to_string()], &|_| false, &|_| false);
        let by = |id: &str| rows.iter().find(|r| r["id"] == id).unwrap().clone();
        assert_eq!(by("anthropic")["key"], "missing");
        assert_eq!(
            by("anthropic")["fix"],
            "store a key here or run omnix setup anthropic"
        );
        assert_eq!(by("anthropic")["registered"], false);
        assert_eq!(by("local")["key"], "n/a");
        assert_eq!(by("local")["registered"], true);
        assert!(by("local").get("fix").is_none());
        assert_eq!(by("claude_code")["binary"], Value::Null);
        assert_eq!(by("claude_code")["fix"], "run omnix setup claude_code");
    }

    #[test]
    fn the_doctor_lists_deepseek_and_takes_and_probes_its_key() {
        let cfg = Config::default();
        let rows = providers(&cfg, &[], &|_| false, &|_| false);
        let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(
            ids,
            [
                "anthropic",
                "openai",
                "deepseek",
                "local",
                "claude_code",
                "codex"
            ]
        );
        let deepseek = &rows[2];
        assert_eq!(deepseek["kind"], "api");
        assert_eq!(deepseek["key"], "missing");
        assert_eq!(
            deepseek["base_url"],
            cfg.providers.deepseek.base_url.as_str()
        );
        assert_eq!(
            deepseek["fix"],
            "store a key here or run omnix setup deepseek"
        );

        let stored = RefCell::new(Vec::new());
        let store = |id: &str, key: &str| {
            stored.borrow_mut().push((id.to_string(), key.to_string()));
            Ok(())
        };
        let body = json!({"provider": "deepseek", "key": "sk-ds"}).to_string();
        assert_eq!(setup_key(body.as_bytes(), &[], &store).0, 200);
        assert_eq!(stored.borrow()[0].0, "deepseek");

        let home = tempfile::tempdir().unwrap();
        let (status, answer) = probe(home.path(), br#"{"provider": "deepseek"}"#);
        assert_eq!(status, 200);
        assert_eq!(answer["provider"], "deepseek");
    }

    #[test]
    fn the_doctor_gives_a_logged_out_cli_its_login_line_and_a_present_key_no_fix() {
        let mut cfg = Config::default();
        cfg.providers.codex.binary = Some("/bin/codex".into());
        cfg.providers.claude_code.binary = Some("/bin/claude".into());
        let rows = providers(&cfg, &[], &|id| id == "openai", &|id| id == "claude_code");
        let by = |id: &str| rows.iter().find(|r| r["id"] == id).unwrap().clone();
        assert_eq!(by("codex")["logged_in"], false);
        assert_eq!(by("codex")["fix"], "run codex login in a terminal");
        assert_eq!(by("claude_code")["logged_in"], true);
        assert!(by("claude_code").get("fix").is_none());
        assert_eq!(by("openai")["key"], "present");
        assert!(by("openai").get("fix").is_none());
    }

    #[test]
    fn the_doctor_reads_the_dictation_engine_and_a_missing_sidecar() {
        let home = tempfile::tempdir().unwrap();
        let cfg = Config::default();
        let d = dictation(home.path(), &cfg, false);
        assert_eq!(d["engine"], cfg.dictation.engine.as_str());
        assert_eq!(d["sidecar"]["binary"], false);
        assert_eq!(d["last"], Value::Null);
    }

    #[test]
    fn a_stored_key_goes_to_the_keyring_and_never_into_the_answer() {
        let stored = RefCell::new(Vec::new());
        let store = |id: &str, key: &str| {
            stored.borrow_mut().push((id.to_string(), key.to_string()));
            Ok(())
        };
        let body = json!({"provider": "anthropic", "key": "  sk-secret-1  "}).to_string();
        let (status, answer) = setup_key(body.as_bytes(), &["openai".to_string()], &store);
        assert_eq!(status, 200);
        assert_eq!(
            answer,
            json!({"provider": "anthropic", "stored": true, "registered": false})
        );
        assert_eq!(
            stored.borrow().as_slice(),
            &[("anthropic".to_string(), "sk-secret-1".to_string())]
        );
    }

    #[test]
    fn a_key_the_keyring_refuses_is_a_500_that_does_not_echo_the_key() {
        let store = |_: &str, key: &str| Err(anyhow::anyhow!("backend said no to {key}"));
        let body = json!({"provider": "openai", "key": "sk-secret-2"}).to_string();
        let (status, answer) = setup_key(body.as_bytes(), &[], &store);
        assert_eq!(status, 500);
        let error = answer["error"].as_str().unwrap();
        assert!(error.starts_with("could not store the key: "), "{error}");
        assert!(!error.contains("sk-secret-2"), "{error}");
    }

    #[test]
    fn a_key_for_a_cli_a_blank_key_or_bad_json_is_refused_before_the_keyring() {
        let store = |_: &str, _: &str| -> anyhow::Result<()> { panic!("must not store") };
        for bad in [
            json!({"provider": "claude_code", "key": "k"}).to_string(),
            json!({"provider": "anthropic", "key": "   "}).to_string(),
            json!({"provider": "anthropic"}).to_string(),
            "not json".to_string(),
        ] {
            assert_eq!(setup_key(bad.as_bytes(), &[], &store).0, 400, "{bad}");
        }
    }

    #[test]
    fn a_probe_names_only_a_keyed_provider_and_an_unanswering_one_is_unreachable() {
        let home = tempfile::tempdir().unwrap();
        for bad in [json!({"provider": "codex"}).to_string(), "{".to_string()] {
            assert_eq!(probe(home.path(), bad.as_bytes()).0, 400, "{bad}");
        }
        let mut cfg = Config::default();
        cfg.providers.local.base_url = "http://127.0.0.1:9".into();
        cfg.save(home.path()).unwrap();
        let (status, answer) = probe(home.path(), br#"{"provider": "local"}"#);
        assert_eq!(status, 200);
        assert_eq!(answer, json!({"provider": "local", "reachable": false}));
    }

    #[test]
    fn dictation_setup_writes_the_engine_and_url_and_refuses_an_unknown_one() {
        let home = tempfile::tempdir().unwrap();
        let body = json!({"engine": "whisper_server", "url": "http://127.0.0.1:8178"}).to_string();
        let (status, answer) = setup_dictation(home.path(), body.as_bytes());
        assert_eq!(status, 200, "{answer}");
        let cfg = Config::load(home.path()).unwrap();
        assert_eq!(cfg.dictation.engine, "whisper_server");
        assert_eq!(cfg.dictation.url.as_deref(), Some("http://127.0.0.1:8178"));
        for bad in [
            json!({"engine": "siri"}).to_string(),
            json!({"engine": "none", "model": "huge.en"}).to_string(),
        ] {
            assert_eq!(setup_dictation(home.path(), bad.as_bytes()).0, 400, "{bad}");
        }
        assert_eq!(
            Config::load(home.path()).unwrap().dictation.engine,
            "whisper_server"
        );
    }

    #[test]
    fn a_dictation_test_takes_one_to_ten_seconds_and_three_by_default() {
        assert_eq!(test_seconds(b"").ok(), Some(3));
        assert_eq!(test_seconds(b"{}").ok(), Some(3));
        assert_eq!(test_seconds(br#"{"seconds": 10}"#).ok(), Some(10));
        for bad in [
            &br#"{"seconds": 0}"#[..],
            br#"{"seconds": 11}"#,
            br#"{"seconds": "3"}"#,
            b"[",
        ] {
            assert_eq!(test_seconds(bad).err().map(|a| a.0), Some(400));
        }
    }

    #[cfg(not(feature = "mic"))]
    #[test]
    fn a_build_without_the_mic_feature_answers_a_dictation_test_501() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(dictation_test(home.path(), b"{}").0, 501);
    }

    #[test]
    fn settings_list_each_file_with_its_permissions_hooks_and_whether_they_run() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let omnix_home = tempfile::tempdir().unwrap();
        let managed = home.path().join("managed").join("managed-settings.json");
        write(
            &home.path().join(".claude").join("settings.json"),
            json!({"permissions": {"allow": ["Read"], "defaultMode": "acceptEdits"},
                   "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "user.sh"}]}]}}),
        );
        write(
            &cwd.path().join(".claude").join("settings.json"),
            json!({"permissions": {"deny": ["Bash(rm:*)"]},
                   "hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "proj.sh"}]}]}}),
        );
        std::fs::write(
            cwd.path().join(".claude").join("settings.local.json"),
            "{bad",
        )
        .unwrap();

        let (status, s) = settings_levels(cwd.path(), home.path(), omnix_home.path(), &managed);
        assert_eq!(status, 200);
        let scopes: Vec<&str> = s["levels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["scope"].as_str().unwrap())
            .collect();
        assert_eq!(scopes, ["user", "project", "local", "managed"]);
        let user = &s["levels"][0];
        assert_eq!(user["permissions"]["allow"], json!(["Read"]));
        assert_eq!(user["permissions"]["defaultMode"], "acceptEdits");
        assert_eq!(user["hooks"][0]["command"], "user.sh");
        assert_eq!(user["runs"], true);
        let project = &s["levels"][1];
        assert_eq!(project["permissions"]["deny"], json!(["Bash(rm:*)"]));
        assert_eq!(project["hooks"][0]["matcher"], "Bash");
        assert_eq!(project["runs"], false, "untrusted project hooks do not run");
        let local = &s["levels"][2];
        assert_eq!(local["exists"], true);
        assert!(local["error"].is_string(), "{local}");
        assert_eq!(s["levels"][3]["exists"], false);
        assert_eq!(s["project"]["trusted"], false);
        assert_eq!(s["errors"].as_array().unwrap().len(), 1);

        let hash = s["project"]["hooks_hash"].as_str().unwrap().to_string();
        let root = s["project"]["root"].as_str().unwrap().to_string();
        hooks::set_trust(omnix_home.path(), &root, &hash, true).unwrap();
        let (_, s) = settings_levels(cwd.path(), home.path(), omnix_home.path(), &managed);
        assert_eq!(s["levels"][1]["runs"], true, "trusted project hooks run");
    }

    #[test]
    fn a_user_disable_all_hooks_stops_every_level_from_running() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let managed = home.path().join("none.json");
        write(
            &home.path().join(".claude").join("settings.json"),
            json!({"disableAllHooks": true,
                   "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "u.sh"}]}]}}),
        );
        let (_, s) = settings_levels(cwd.path(), home.path(), home.path(), &managed);
        assert_eq!(s["disable_all_hooks"], true);
        assert_eq!(s["levels"][0]["runs"], false);
        assert_eq!(s["mode"], "default");
    }

    #[test]
    fn the_docs_route_serves_the_desktop_doc() {
        let (status, body) = docs();
        assert_eq!(status, 200);
        assert!(
            body["markdown"]
                .as_str()
                .unwrap()
                .starts_with("# The desktop app")
        );
    }

    #[test]
    fn the_desktop_doc_is_kept_compressed_and_served_whole() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/omnix-desktop.md");
        let source = std::fs::read_to_string(path).unwrap();
        let (_, body) = docs();
        assert_eq!(body["markdown"].as_str(), Some(source.as_str()));
        assert!(
            DOCS_GZ.len() * 2 < source.len(),
            "the doc takes {} bytes in the binary for {} on disk",
            DOCS_GZ.len(),
            source.len()
        );
    }
}

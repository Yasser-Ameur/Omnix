//! `omnix mods test <dir>` (`docs/omnix.md` 4.18): every `*.test.ts` and
//! `*.test.tsx` in a mod folder run on the same runtime a mod loads in,
//! each in an environment of its own beside the mod's module, with the
//! harness `omnix/test` (alias `claude-code/test`) exporting `test`,
//! `expect` and `engine`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use super::loader;
use super::runtime::{Env, EnvSpec};

/// How long one test file may run in all.
pub const FILE_LIMIT: Duration = Duration::from_secs(60);

/// One test's outcome.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    /// The test file, relative to the mod folder.
    pub file: String,
    pub name: String,
    pub ok: bool,
    /// Why it failed.
    pub message: Option<String>,
}

/// Runs every test file under `dir`; `Err` when the mod itself does not
/// load (its refusals, or its module's error).
pub fn run(dir: &Path) -> Result<Vec<Outcome>, String> {
    let analysis = super::validate::analyze(dir);
    if !analysis.refusals.is_empty() {
        return Err(analysis.refusals.join("; "));
    }
    let manifest = analysis.manifest.ok_or("the manifest could not be read")?;
    let module = loader::module_path(dir)?;
    let mut out = Vec::new();
    for file in test_files(dir) {
        let rel = file
            .strip_prefix(dir)
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        let fail = |message: String| Outcome {
            file: rel.clone(),
            name: "(the file)".into(),
            ok: false,
            message: Some(message),
        };
        let env = match Env::start(&EnvSpec {
            root: dir,
            module: &module,
            budget: super::BUDGET,
            tests: true,
        }) {
            Ok(env) => env,
            Err(e) => {
                out.push(fail(e));
                continue;
            }
        };
        match env.run_tests(&manifest.name, &file, FILE_LIMIT) {
            Ok(text) => {
                let results: Vec<Value> = serde_json::from_str(&text).unwrap_or_default();
                for r in results {
                    out.push(Outcome {
                        file: rel.clone(),
                        name: r["name"].as_str().unwrap_or_default().to_string(),
                        ok: r["ok"] == true,
                        message: r["message"].as_str().map(str::to_string),
                    });
                }
            }
            Err(e) => out.push(fail(e)),
        }
    }
    Ok(out)
}

/// The report `omnix mods test` prints, and whether every test passed.
pub fn report(outcomes: &[Outcome]) -> (String, bool) {
    let mut text = String::new();
    for o in outcomes {
        match &o.message {
            None => text.push_str(&format!("ok   {}: {}\n", o.file, o.name)),
            Some(m) => text.push_str(&format!("FAIL {}: {}: {m}\n", o.file, o.name)),
        }
    }
    let failed = outcomes.iter().filter(|o| !o.ok).count();
    if outcomes.is_empty() {
        text.push_str("no *.test.ts files\n");
    } else {
        text.push_str(&format!(
            "{} passed, {failed} failed\n",
            outcomes.len() - failed
        ));
    }
    (text, failed == 0)
}

/// The test files under `dir`, sorted, never in `node_modules` or the
/// declarations the engine writes.
fn test_files(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = loader::stamps(dir)
        .into_keys()
        .filter(|p| {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            name.ends_with(".test.ts") || name.ends_with(".test.tsx")
        })
        .collect();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, rel: &str, text: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn a_mods_tests_run_against_its_register_with_a_fake_dollar() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), loader::MANIFEST, r#"{"name": "guard"}"#);
        write(
            dir.path(),
            loader::HOOKS,
            r#"{"modules": ["./register.ts"]}"#,
        );
        write(
            dir.path(),
            "hooks/register.ts",
            "export const register = on => { on('tool.call', { tool: 'Bash' }, async ($, e, next) => { await $.ui.status('ran ' + e.command); return e.command.startsWith('rm') ? { deny: 'no' } : next(e) }) }",
        );
        write(
            dir.path(),
            "tests/guard.test.ts",
            r#"import { test, expect, engine } from 'omnix/test'
test('denies a removal', async () => {
  const $ = engine()
  const out = await $.dispatch('tool.call', { tool: 'Bash', tool_use_id: 't', command: 'rm -rf x' })
  expect(out).toEqual({ deny: 'no' })
  expect($.calls[0].op).toBe('ui.status')
})
test('lets the rest through', async () => {
  const out = await engine().dispatch('tool.call', { tool: 'Bash', tool_use_id: 't', command: 'ls' })
  expect(out.deny).toBeUndefined()
})
test('a failing one', () => { expect(1).toBe(2) })
test('a job that throws on the way is dropped', async () => {
  queueMicrotask(() => { throw new Error('job') })
  await null
})
"#,
        );
        let outcomes = run(dir.path()).unwrap();
        let (text, ok) = report(&outcomes);
        assert!(!ok, "{text}");
        assert!(
            text.contains("ok   tests/guard.test.ts: denies a removal"),
            "{text}"
        );
        assert!(
            text.contains("ok   tests/guard.test.ts: lets the rest through"),
            "{text}"
        );
        assert!(
            text.contains("FAIL tests/guard.test.ts: a failing one: expected 1 to be 2"),
            "{text}"
        );
        assert!(text.contains("3 passed, 1 failed"), "{text}");
    }
}

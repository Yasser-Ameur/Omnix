//! `omnix bench <capability> <golden.jsonl>` (`docs/omnix.md` 4.3, 4.9): runs
//! a capability's golden set through every candidate of its route, pinned
//! one at a time, and scores the fraction of rows each candidate passes.
//!
//! Only deterministic checks run here (`contains`, `equals_json`,
//! `schema_valid`); no model judges an answer.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use omnix::model::{Block, Message, Request, Role};
use omnix::providers::Provider;
use omnix::router::{Candidate, Route, Router};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Config;
use crate::scores::{Score, Scores};

/// One line of a golden file: a prompt and what a candidate's answer must
/// satisfy, written by hand for a capability before any run exists to
/// record.
#[derive(Debug, Clone, Deserialize)]
pub struct GoldenRow {
    pub prompt: String,
    #[serde(default)]
    pub system: Option<String>,
    #[serde(default)]
    pub schema: Option<Value>,
    pub expect: Expect,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Expect {
    #[serde(default)]
    pub contains: Option<Vec<String>>,
    #[serde(default)]
    pub equals_json: Option<Value>,
    #[serde(default)]
    pub schema_valid: Option<bool>,
}

pub fn read_golden(path: &Path) -> Result<Vec<GoldenRow>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .enumerate()
        .map(|(i, l)| {
            serde_json::from_str(l).with_context(|| format!("{}: line {}", path.display(), i + 1))
        })
        .collect()
}

/// Every expectation on `row` holding against `text`, the candidate's plain
/// text answer.
fn row_passes(row: &GoldenRow, text: &str) -> bool {
    if let Some(needles) = &row.expect.contains
        && !needles.iter().all(|n| text.contains(n.as_str()))
    {
        return false;
    }
    if let Some(want) = &row.expect.equals_json {
        let Ok(got) = serde_json::from_str::<Value>(text) else {
            return false;
        };
        if &got != want {
            return false;
        }
    }
    if row.expect.schema_valid == Some(true) {
        let Some(schema) = &row.schema else {
            return false;
        };
        let Ok(got) = serde_json::from_str::<Value>(text) else {
            return false;
        };
        let Ok(validator) = jsonschema::validator_for(schema) else {
            return false;
        };
        if !validator.is_valid(&got) {
            return false;
        }
    }
    true
}

/// One candidate's tally over the golden set: how many of the rows it ran
/// passed, before the budget cut it short.
#[derive(Debug, Clone, Serialize)]
pub struct CandidateResult {
    pub candidate: Candidate,
    pub rows_run: usize,
    pub passed: usize,
    pub cost_usd: f64,
    pub mean_latency_ms: f64,
}

impl CandidateResult {
    pub fn score(&self) -> f64 {
        if self.rows_run == 0 {
            0.0
        } else {
            self.passed as f64 / self.rows_run as f64
        }
    }
}

/// Runs every row in `rows` through each of `candidates`, one candidate
/// pinned at a time in a throwaway single candidate route, until either
/// every row of every candidate has run or the running cost crosses
/// `budget_usd`. Returns each candidate's tally plus whether the budget cut
/// the run short, in the order `candidates` was given. `minimal` (`omnix
/// bench --minimal`) runs each row as a tool loop offered
/// only `run_command` and `apply_patch` (`run_minimal`), measuring the
/// model without the harness's other tools.
pub fn run_bench(
    capability: &str,
    rows: &[GoldenRow],
    candidates: &[Candidate],
    providers: &BTreeMap<String, Box<dyn Provider>>,
    prices: &BTreeMap<String, omnix::prices::Price>,
    budget_usd: f64,
    minimal: bool,
) -> (Vec<CandidateResult>, bool) {
    let mut results = Vec::with_capacity(candidates.len());
    let mut spent = 0.0;
    let mut budget_stopped = false;
    'candidates: for candidate in candidates {
        let mut route_map = BTreeMap::new();
        route_map.insert(
            capability.to_string(),
            Route {
                candidates: vec![candidate.clone()],
                ..Default::default()
            },
        );
        let mut router = Router::new(route_map, 300);
        let mut result = CandidateResult {
            candidate: candidate.clone(),
            rows_run: 0,
            passed: 0,
            cost_usd: 0.0,
            mean_latency_ms: 0.0,
        };
        let mut total_latency_ms = 0.0;
        for row in rows {
            let req = Request {
                model: String::new(),
                system: row.system.clone().unwrap_or_default(),
                messages: vec![Message {
                    role: Role::User,
                    content: vec![Block::Text {
                        text: row.prompt.clone(),
                    }],
                }],
                output_schema: row.schema.clone(),
                ..Default::default()
            };
            let started = Instant::now();
            let at = omnix::providers::limits::now_secs();
            let answer = if minimal {
                run_minimal(&mut router, capability, req, providers, prices)
            } else {
                router
                    .run(capability, &req, providers, None, None)
                    .ok()
                    .map(|o| {
                        let cost = if candidate.provider == "local" {
                            0.0
                        } else {
                            omnix::prices::cost(
                                &o.response.usage,
                                omnix::prices::rate_at(prices, &candidate.model, at),
                            )
                            .unwrap_or(0.0)
                        };
                        (text_of(&o.response.message), cost)
                    })
            };
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            result.rows_run += 1;
            total_latency_ms += elapsed_ms;
            // A row that could not even get a response fails it, same as
            // one whose answer did not match.
            if let Some((text, cost)) = answer {
                if row_passes(row, &text) {
                    result.passed += 1;
                }
                result.cost_usd += cost;
                spent += cost;
            }
            if spent >= budget_usd {
                budget_stopped = true;
                result.mean_latency_ms = total_latency_ms / result.rows_run as f64;
                results.push(result);
                break 'candidates;
            }
        }
        result.mean_latency_ms = if result.rows_run == 0 {
            0.0
        } else {
            total_latency_ms / result.rows_run as f64
        };
        results.push(result);
    }
    (results, budget_stopped)
}

fn text_of(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|b| match b {
            Block::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// One row as a tool loop offered `run_command` and `apply_patch` alone
/// (`omnix::tools::Profile::Minimal`), rooted in a fresh temp folder its
/// commands run in under `workspace-write`, so a benchmark task touches
/// nothing of the machine's own; no call asks. The answer is the last
/// reply's text, the cost what the run priced.
fn run_minimal(
    router: &mut Router,
    capability: &str,
    req: Request,
    providers: &BTreeMap<String, Box<dyn Provider>>,
    prices: &BTreeMap<String, omnix::prices::Price>,
) -> Option<(String, f64)> {
    let dir = std::env::temp_dir().join(format!("omnix-bench-{}", crate::ids::new_run_id()));
    let answer = run_minimal_in(&dir, router, capability, req, providers, prices);
    let _ = std::fs::remove_dir_all(&dir);
    answer
}

fn run_minimal_in(
    dir: &Path,
    router: &mut Router,
    capability: &str,
    req: Request,
    providers: &BTreeMap<String, Box<dyn Provider>>,
    prices: &BTreeMap<String, omnix::prices::Price>,
) -> Option<(String, f64)> {
    use omnix::tools::sandbox::{Mode, Policy};
    let root = dir.join("work");
    let temp = dir.join("tmp");
    std::fs::create_dir_all(&root).ok()?;
    std::fs::create_dir_all(&temp).ok()?;
    let mut local = omnix::tools::LocalTools::new(root.clone());
    local.allow_command = true;
    local.command.sandbox = Some(std::sync::Arc::new(move || Policy {
        mode: Mode::WorkspaceWrite,
        root: root.clone(),
        temp: temp.clone(),
        deny_read: Vec::new(),
        hidden: Vec::new(),
        omnix_home: None,
    }));
    let handler = omnix::tools::Profiled {
        inner: &local,
        profile: omnix::tools::Profile::Minimal,
    };
    let mut log = omnix::run::RunLog::new(dir.join("log"), "bench");
    let result = omnix::run::run(
        router,
        providers,
        capability,
        req,
        &handler,
        &mut log,
        prices,
        omnix::run::Limits {
            max_turns: 25,
            max_budget_usd: 0.0,
            output_cap_bytes: omnix::truncate::DEFAULT_OUTPUT_CAP,
            should_stop: None,
            output_policy: None,
        },
        None,
    )
    .ok()?;
    let text = result
        .messages
        .iter()
        .rev()
        .find(|m| m.role == Role::Assistant)
        .map(text_of)
        .unwrap_or_default();
    Some((text, result.cost_usd.unwrap_or(0.0)))
}

/// `all` (the capability's configured route) or an explicit
/// `provider/model,provider/model` list; effort is carried over from the
/// route when a listed pair matches one of its candidates, `None` otherwise.
fn resolve_candidates(cfg: &Config, capability: &str, arg: &str) -> Vec<Candidate> {
    let route_candidates = cfg
        .routes
        .get(capability)
        .or_else(|| cfg.routes.get("default"))
        .map(|r| r.candidates.clone())
        .unwrap_or_default();
    if arg == "all" {
        return route_candidates;
    }
    arg.split(',')
        .filter(|s| !s.trim().is_empty())
        .filter_map(|pair| {
            let (provider, model) = pair.trim().split_once('/')?;
            let effort = route_candidates
                .iter()
                .find(|c| c.provider == provider && c.model == model)
                .and_then(|c| c.effort.clone());
            Some(Candidate {
                provider: provider.to_string(),
                model: model.to_string(),
                effort,
            })
        })
        .collect()
}

pub fn bench(
    home: &Path,
    capability: String,
    golden: PathBuf,
    candidates_arg: String,
    budget_usd: f64,
    minimal: bool,
) -> Result<i32> {
    let cfg = Config::load(home)?;
    cfg.compact.install()?;
    let providers = crate::commands::providers_killed_on_exit(&cfg)?;
    let rows = read_golden(&golden)?;
    let candidates = resolve_candidates(&cfg, &capability, &candidates_arg);
    if candidates.is_empty() {
        println!("no candidates to bench for `{capability}` (empty route and none named)");
        return Ok(0);
    }
    let mut prices = omnix::prices::default_table();
    prices.extend(cfg.prices.clone());

    let (results, budget_stopped) = run_bench(
        &capability,
        &rows,
        &candidates,
        &providers,
        &prices,
        budget_usd,
        minimal,
    );

    let mut scores = Scores::load(home)?;
    let at = chrono::Utc::now().to_rfc3339();
    let by_capability = scores.0.entry(capability.clone()).or_default();
    for r in &results {
        by_capability.insert(
            format!("{}/{}", r.candidate.provider, r.candidate.model),
            Score {
                score: r.score(),
                n: r.rows_run as u32,
                at: at.clone(),
            },
        );
    }
    scores.save(home)?;

    println!("candidate\tscore\trows\tcost\tmean_latency_ms");
    for r in &results {
        println!(
            "{}/{}\t{:.2}\t{}\t${:.4}\t{:.0}",
            r.candidate.provider,
            r.candidate.model,
            r.score(),
            r.rows_run,
            r.cost_usd,
            r.mean_latency_ms
        );
    }
    if budget_stopped {
        println!(
            "stopped: budget of ${budget_usd:.2} reached before every candidate ran every row"
        );
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::MockServer;
    use omnix::providers::anthropic::AnthropicProvider;
    use serde_json::json;

    fn anthropic_text(server: &MockServer, text: &str) {
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(200).json_body(json!({
                "content": [{"type": "text", "text": text}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
    }

    fn row(prompt: &str, contains: &str) -> GoldenRow {
        GoldenRow {
            prompt: prompt.into(),
            system: None,
            schema: None,
            expect: Expect {
                contains: Some(vec![contains.into()]),
                equals_json: None,
                schema_valid: None,
            },
        }
    }

    #[test]
    fn a_candidate_that_answers_right_scores_above_one_that_does_not() {
        let good = MockServer::start();
        anthropic_text(&good, "the answer is yes");
        let bad = MockServer::start();
        anthropic_text(&bad, "no idea");

        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        providers.insert(
            "good".into(),
            Box::new(AnthropicProvider::new(good.base_url(), "k")),
        );
        providers.insert(
            "bad".into(),
            Box::new(AnthropicProvider::new(bad.base_url(), "k")),
        );

        let rows = vec![row("is it yes", "yes"), row("is it yes again", "yes")];
        let candidates = vec![
            Candidate {
                provider: "good".into(),
                model: "claude-sonnet-5".into(),
                effort: None,
            },
            Candidate {
                provider: "bad".into(),
                model: "claude-sonnet-5".into(),
                effort: None,
            },
        ];
        let prices = omnix::prices::default_table();
        let (results, budget_stopped) =
            run_bench("work", &rows, &candidates, &providers, &prices, 10.0, false);
        assert!(!budget_stopped);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].candidate.provider, "good");
        assert_eq!(results[0].score(), 1.0);
        assert_eq!(results[0].rows_run, 2);
        assert_eq!(results[1].candidate.provider, "bad");
        assert_eq!(results[1].score(), 0.0);
    }

    /// `--minimal` offers the model `run_command` and
    /// `apply_patch` and nothing else, through the tool loop.
    #[test]
    fn minimal_offers_only_run_command_and_apply_patch() {
        let server = MockServer::start();
        let minimal = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions")
                .is_true(|r| {
                    let b: Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                    let mut names: Vec<&str> = b["tools"]
                        .as_array()
                        .map(|t| {
                            t.iter()
                                .filter_map(|t| t["function"]["name"].as_str())
                                .collect()
                        })
                        .unwrap_or_default();
                    names.sort();
                    names == ["apply_patch", "run_command"]
                });
            then.status(200).json_body(json!({
                "choices": [{"message": {"content": "the answer is 4"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1}
            }));
        });
        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        providers.insert(
            "local".into(),
            Box::new(omnix::providers::local::LocalProvider::new(
                server.base_url(),
            )),
        );
        let candidates = vec![Candidate {
            provider: "local".into(),
            model: "m".into(),
            effort: None,
        }];
        let prices = omnix::prices::default_table();
        let rows = vec![row("2 + 2?", "4")];
        let (results, _) = run_bench("work", &rows, &candidates, &providers, &prices, 1.0, true);
        minimal.assert();
        assert_eq!(results[0].score(), 1.0);
        // Without the flag no tool is offered at all.
        let (results, _) = run_bench("work", &rows, &candidates, &providers, &prices, 1.0, false);
        assert_eq!(
            results[0].score(),
            0.0,
            "the mock answers only the minimal set"
        );
    }

    #[test]
    fn one_candidate_passing_one_row_of_two_scores_a_half() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(200).json_body(json!({
                "content": [{"type": "text", "text": "yes"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        providers.insert(
            "p".into(),
            Box::new(AnthropicProvider::new(server.base_url(), "k")),
        );
        let rows = vec![row("q1", "yes"), row("q2", "no")];
        let candidates = vec![Candidate {
            provider: "p".into(),
            model: "claude-sonnet-5".into(),
            effort: None,
        }];
        let prices = omnix::prices::default_table();
        let (results, _) = run_bench("work", &rows, &candidates, &providers, &prices, 10.0, false);
        assert_eq!(results[0].passed, 1);
        assert_eq!(results[0].rows_run, 2);
        assert_eq!(results[0].score(), 0.5);
    }

    #[test]
    fn the_budget_stops_the_whole_bench_and_says_so() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(200).json_body(json!({
                "content": [{"type": "text", "text": "yes"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1_000_000, "output_tokens": 1_000_000}
            }));
        });
        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        providers.insert(
            "p".into(),
            Box::new(AnthropicProvider::new(server.base_url(), "k")),
        );
        // sonnet costs $2 in + $10 out per million; one row already crosses
        // a one dollar budget, so the second row of the first candidate,
        // and the whole second candidate, never run.
        let rows = vec![row("q1", "yes"), row("q2", "yes")];
        let candidates = vec![
            Candidate {
                provider: "p".into(),
                model: "claude-sonnet-5".into(),
                effort: None,
            },
            Candidate {
                provider: "p".into(),
                model: "claude-sonnet-5".into(),
                effort: None,
            },
        ];
        let prices = omnix::prices::default_table();
        let (results, budget_stopped) =
            run_bench("work", &rows, &candidates, &providers, &prices, 1.0, false);
        assert!(budget_stopped);
        assert_eq!(results.len(), 1, "the second candidate never starts");
        assert_eq!(
            results[0].rows_run, 1,
            "the first candidate stops after one row"
        );
    }

    #[test]
    fn resolve_candidates_all_reads_the_configured_route() {
        let mut cfg = Config::default();
        let candidates = resolve_candidates(&cfg, "default", "all");
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].model, "claude-sonnet-5-5");
        cfg.routes.clear();
        assert!(resolve_candidates(&cfg, "default", "all").is_empty());
    }

    #[test]
    fn resolve_candidates_explicit_list_carries_over_the_routes_effort() {
        let cfg = Config::default();
        let candidates = resolve_candidates(
            &cfg,
            "default",
            "anthropic/claude-sonnet-5-5,openai/gpt-6-sol",
        );
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].effort.as_deref(), Some("medium"));
        assert_eq!(candidates[1].effort, None);
    }
}

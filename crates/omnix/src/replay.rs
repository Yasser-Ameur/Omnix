//! Replaying a run's log offline (`docs/omnix.md` 1b's "Resume and replay"
//! row, section 4.6): every assistant message's read tool calls are
//! dispatched again, in order, to a `ToolHandler` that makes no network
//! call, and the result is compared to what the log already recorded for
//! the same call. A replay never writes: a logged call that is not a reader
//! (`permissions::is_reader`: `apply_patch`, `run_command`, an MCP tool) is
//! reported as skipped and never dispatched.
//! `apps/omnix/src/commands.rs`'s `runs <id> --replay` is a thin caller over
//! `replay`, so a test can drive the pure function here with a fake handler
//! instead of `LocalTools` and the real filesystem.
//!
//! The comparison is against the *untruncated* string `run.rs` and
//! `turn.rs` both build with `value.to_string()` before `truncate_middle`
//! shortens it for the log; a call whose logged result was long enough to
//! be cut reads as "differed" here even when nothing actually changed. That
//! is the plainest reading of "compared to the logged results" this crate
//! can make with no access to the run's `output_cap_bytes`, which is a
//! caller-side `Limits` field, not something the log itself carries.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;

use crate::conventions::permissions::{canonical, is_reader};
use crate::model::{Block, Message, ToolHandler, ToolOutcome};
use crate::prices::{self, Price};

/// What replaying one logged call found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The read answered with the same content (and `is_error`) the log has.
    Matched,
    /// The read answered differently, or the log holds no result for it.
    Differed,
    /// A write, never run again.
    Skipped,
}

/// One tool call replayed: its name and its verdict.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallReport {
    pub name: String,
    pub verdict: Verdict,
}

/// One turn's tool calls plus its cost, priced from the turn's own `usage`
/// item against the price table (`prices::cost`), never recomputed from a
/// live call since replay makes none.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnReport {
    pub tool_calls: Vec<ToolCallReport>,
    pub cost_usd: Option<f64>,
    /// The provider that answered the turn, which `prices::cost_label`
    /// reads (a `local` turn prints `free`).
    pub provider: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReplayReport {
    pub turns: Vec<TurnReport>,
}

impl ReplayReport {
    /// The lines `runs <id> --replay` prints: one per tool call (`name:
    /// matched`, `name: differed` or `name: skipped (a write)`), then that
    /// turn's priced cost, in log order.
    pub fn lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (i, turn) in self.turns.iter().enumerate() {
            for call in &turn.tool_calls {
                let verdict = match call.verdict {
                    Verdict::Matched => "matched",
                    Verdict::Differed => "differed",
                    Verdict::Skipped => "skipped (a write)",
                };
                out.push(format!("{}: {verdict}", call.name));
            }
            let cost = prices::cost_label(&turn.provider, turn.cost_usd);
            out.push(format!("turn {}: {cost}", i + 1));
        }
        out
    }
}

/// A `usage` item's cost for `model`: at the rate in force at its
/// `started_at` (`docs/omnix.md` 4.10, the unix second its turn's first request
/// started; `prices::rate_at`, DeepSeek's peak hours) when it carries one;
/// else the `cost_usd` it logged, since an item from before `started_at`
/// cannot say which rate applied; else the model's own row. A turn that
/// crossed a peak boundary reprices at its start's rate, while its logged
/// `cost_usd` priced each request at its own.
pub fn usage_cost(
    data: &Value,
    model: &str,
    prices_table: &BTreeMap<String, Price>,
) -> Option<f64> {
    let usage = serde_json::from_value(data.clone()).ok()?;
    if let Some(at) = data.get("started_at").and_then(Value::as_i64) {
        return prices::cost(&usage, prices::rate_at(prices_table, model, at));
    }
    if let Some(logged) = data.get("cost_usd").and_then(Value::as_f64) {
        return Some(logged);
    }
    prices::cost(&usage, prices_table.get(model))
}

/// Replays `items` (a run log as `log::read` hands it back, header first)
/// against `handler`: each assistant message's read tool calls are
/// dispatched to it in order (a write is reported skipped, never sent), compared to the `tool.result` item the log carries for the
/// same id, and grouped into the turn whose trailing `usage` item closes
/// them. A `route` item reprices every turn that follows at its model.
pub fn replay(
    items: &[Value],
    handler: &dyn ToolHandler,
    prices_table: &BTreeMap<String, Price>,
) -> ReplayReport {
    let logged_results = collect_logged_results(items);

    let mut model = items
        .first()
        .and_then(|header| header.get("model"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut provider = items
        .first()
        .and_then(|header| header.get("provider"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    let mut report = ReplayReport::default();
    let mut current = TurnReport::default();

    for item in items {
        let Some(kind) = item.get("item").and_then(Value::as_str) else {
            continue; // the header line, already read above.
        };
        match kind {
            "route" => {
                if let Some(m) = item["data"]["model"].as_str() {
                    model = m.to_string();
                }
                if let Some(p) = item["data"]["provider"].as_str() {
                    provider = p.to_string();
                }
            }
            "assistant" => {
                let Ok(message) = serde_json::from_value::<Message>(item["data"].clone()) else {
                    continue;
                };
                for call in tool_calls(&message) {
                    let verdict = if !is_reader(canonical(&call.name)) {
                        Verdict::Skipped
                    } else if matches_logged(
                        &handler.call(&call.name, &call.input),
                        logged_results.get(&call.id),
                    ) {
                        Verdict::Matched
                    } else {
                        Verdict::Differed
                    };
                    current.tool_calls.push(ToolCallReport {
                        name: call.name,
                        verdict,
                    });
                }
            }
            "usage" => {
                current.cost_usd = usage_cost(&item["data"], &model, prices_table);
                current.provider = provider.clone();
                report.turns.push(std::mem::take(&mut current));
            }
            _ => {}
        }
    }
    // A turn with tool calls but no closing `usage` item (the log ends mid
    // turn, an abort or a crash) still reports what it dispatched, priced
    // as `None` rather than dropped on the floor.
    if !current.tool_calls.is_empty() {
        current.provider = provider;
        report.turns.push(current);
    }
    report
}

struct ToolCall {
    id: String,
    name: String,
    input: Value,
}

fn tool_calls(message: &Message) -> Vec<ToolCall> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            Block::ToolUse { id, name, input } => Some(ToolCall {
                id: id.clone(),
                name: name.clone(),
                input: input.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// `id -> (content, is_error)` off every `tool.result` item, the shape
/// `run.rs` and `turn.rs` both append: `{"id", "name", "is_error",
/// "content"}`, `content` the string that went back to the model (an own
/// tool's object result read back as that string, `log::model_content`).
fn collect_logged_results(items: &[Value]) -> HashMap<String, (String, bool)> {
    items
        .iter()
        .filter(|item| item["item"] == "tool.result")
        .filter_map(|item| {
            let id = item["data"]["id"].as_str()?.to_string();
            let content = match crate::log::model_content(&item["data"]["content"]) {
                Value::String(text) => text,
                _ => String::new(),
            };
            let is_error = item["data"]["is_error"].as_bool().unwrap_or(false);
            Some((id, (content, is_error)))
        })
        .collect()
}

/// Whether replaying the call reached the same content (and the same
/// error-ness) the log already has for its id. No logged result at all
/// (the call parked, or the log never got that far) counts as a
/// difference, since replay always produces something to compare.
fn matches_logged(outcome: &ToolOutcome, logged: Option<&(String, bool)>) -> bool {
    let Some((logged_content, logged_is_error)) = logged else {
        return false;
    };
    let (content, is_error) = match outcome {
        ToolOutcome::Ok(value) => (value.to_string(), false),
        ToolOutcome::Denied(reason) => (reason.clone(), true),
        // A crash mid replay is not the logged outcome either way.
        ToolOutcome::Proposed(_) | ToolOutcome::Crashed(_) => return false,
    };
    &content == logged_content && is_error == *logged_is_error
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ToolSpec;
    use serde_json::json;

    /// Answers every call the same way regardless of arguments, the
    /// simplest fake that can prove `replay` dispatches calls and compares
    /// their results rather than trusting the log.
    struct FakeHandler {
        answer: fn(&str, &Value) -> ToolOutcome,
    }

    impl ToolHandler for FakeHandler {
        fn specs(&self) -> Vec<ToolSpec> {
            Vec::new()
        }
        fn call(&self, name: &str, args: &Value) -> ToolOutcome {
            (self.answer)(name, args)
        }
    }

    fn assistant_with_tool_use(id: &str, name: &str, input: Value) -> Value {
        json!({
            "item": "assistant",
            "data": {
                "role": "assistant",
                "content": [{"type": "tool_use", "id": id, "name": name, "input": input}],
            },
        })
    }

    fn tool_result(id: &str, name: &str, content: &str, is_error: bool) -> Value {
        json!({
            "item": "tool.result",
            "data": {"id": id, "name": name, "is_error": is_error, "content": content},
        })
    }

    fn usage(input: u64, output: u64) -> Value {
        json!({"item": "usage", "data": {"input": input, "output": output, "cache_read": 0, "cache_write": 0, "reasoning": 0}})
    }

    #[test]
    fn a_call_that_still_answers_the_same_way_reports_matched() {
        let items = vec![
            json!({"v": 1, "id": "r1", "capability": "default", "model": "claude-sonnet-5"}),
            assistant_with_tool_use("c1", "list_dir", json!({"path": "."})),
            tool_result("c1", "list_dir", "\"a.txt\"", false),
            usage(10, 5),
        ];
        let handler = FakeHandler {
            answer: |_, _| ToolOutcome::Ok(Value::String("a.txt".to_string())),
        };
        let prices = crate::prices::default_table();
        let report = replay(&items, &handler, &prices);
        assert_eq!(report.turns.len(), 1);
        assert_eq!(
            report.turns[0].tool_calls,
            vec![ToolCallReport {
                name: "list_dir".into(),
                verdict: Verdict::Matched,
            }]
        );
    }

    #[test]
    fn a_call_that_now_answers_differently_reports_differed() {
        let items = vec![
            json!({"v": 1, "id": "r1", "capability": "default", "model": "claude-sonnet-5"}),
            assistant_with_tool_use("c1", "list_dir", json!({"path": "."})),
            tool_result("c1", "list_dir", "\"a.txt\"", false),
            usage(10, 5),
        ];
        let handler = FakeHandler {
            answer: |_, _| ToolOutcome::Ok(Value::String("a.txt, b.txt".to_string())),
        };
        let prices = crate::prices::default_table();
        let report = replay(&items, &handler, &prices);
        assert_eq!(report.turns[0].tool_calls[0].verdict, Verdict::Differed);
    }

    #[test]
    fn a_logged_write_is_skipped_and_never_dispatched() {
        let items = vec![
            json!({"v": 1, "id": "r1", "capability": "default", "model": "claude-sonnet-5"}),
            assistant_with_tool_use("c1", "run_command", json!({"command": ["echo", "hi"]})),
            tool_result("c1", "run_command", "hi", false),
            assistant_with_tool_use("c2", "Edit", json!({"file_path": "a.txt"})),
            assistant_with_tool_use("c3", "mcp__notes__save", json!({})),
            usage(10, 5),
        ];
        let handler = FakeHandler {
            answer: |name, _| panic!("replay dispatched the write `{name}`"),
        };
        let prices = crate::prices::default_table();
        let report = replay(&items, &handler, &prices);
        assert_eq!(
            report.lines()[..3],
            [
                "run_command: skipped (a write)",
                "Edit: skipped (a write)",
                "mcp__notes__save: skipped (a write)"
            ]
        );
    }

    /// A log holding an `apply_patch` and a `read_file`, replayed against
    /// the real `LocalTools` on a folder holding `a.txt`.
    fn patch_then_read(logged_read: &str) -> Vec<Value> {
        let patch = "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+two\n*** End Patch";
        vec![
            json!({"v": 1, "id": "r1", "capability": "default", "model": "claude-sonnet-5"}),
            assistant_with_tool_use("c1", "apply_patch", json!({"patch": patch})),
            tool_result("c1", "apply_patch", "\"updated a.txt\"", false),
            assistant_with_tool_use("c2", "read_file", json!({"path": "a.txt"})),
            tool_result("c2", "read_file", logged_read, false),
            usage(10, 5),
        ]
    }

    /// A folder holding `a.txt` (`one`), its tools, and what reading it
    /// answers now: the result a run made there would have logged.
    fn folder_with_a_file() -> (tempfile::TempDir, crate::tools::LocalTools, String) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        let tools = crate::tools::LocalTools::new(dir.path());
        let ToolOutcome::Ok(read) = tools.call("read_file", &json!({"path": "a.txt"})) else {
            panic!("read_file failed");
        };
        (dir, tools, read.to_string())
    }

    #[test]
    fn a_logged_apply_patch_replays_without_touching_the_file() {
        let (dir, tools, read) = folder_with_a_file();
        let prices = crate::prices::default_table();
        let report = replay(&patch_then_read(&read), &tools, &prices);
        assert_eq!(
            report.lines()[..2],
            ["apply_patch: skipped (a write)", "read_file: matched"]
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "one\n",
            "a replay never writes"
        );
    }

    #[test]
    fn a_read_of_a_file_changed_since_the_run_reports_differed() {
        let (dir, tools, read) = folder_with_a_file();
        std::fs::write(dir.path().join("a.txt"), "changed\n").unwrap();
        let prices = crate::prices::default_table();
        let report = replay(&patch_then_read(&read), &tools, &prices);
        assert_eq!(report.lines()[1], "read_file: differed");
    }

    #[test]
    fn each_turns_usage_prices_at_the_model_current_when_it_closed() {
        let items = vec![
            json!({"v": 1, "id": "r1", "capability": "default", "model": "claude-sonnet-5"}),
            usage(1_000_000, 1_000_000),
        ];
        let handler = FakeHandler {
            answer: |_, _| ToolOutcome::Ok(Value::Null),
        };
        let prices = crate::prices::default_table();
        let report = replay(&items, &handler, &prices);
        assert_eq!(report.turns.len(), 1);
        // sonnet: $2 in + $10 out per million.
        assert_eq!(report.turns[0].cost_usd, Some(12.0));
    }

    #[test]
    fn a_usage_item_prices_at_its_started_at_rate_and_an_older_one_keeps_its_logged_cost() {
        let prices = crate::prices::default_table();
        // 2026-10-05, a Monday: 02:00 UTC is peak, 12:00 is not.
        let monday = 1_791_158_400;
        let data = |at: Option<i64>, logged: Option<f64>| {
            let mut d = json!({"input": 1_000_000, "output": 0, "cache_read": 0, "cache_write": 0, "reasoning": 0});
            if let Some(at) = at {
                d["started_at"] = json!(at);
            }
            if let Some(c) = logged {
                d["cost_usd"] = json!(c);
            }
            d
        };
        let at = |d: &Value| usage_cost(d, "deepseek-v4-pro", &prices).unwrap();
        assert!((at(&data(Some(monday + 2 * 3_600), Some(9.0))) - 1.32).abs() < 1e-9);
        assert!((at(&data(Some(monday + 12 * 3_600), None)) - 0.66).abs() < 1e-9);
        assert_eq!(
            at(&data(None, Some(1.32))),
            1.32,
            "an older item keeps what it logged"
        );
        assert!((at(&data(None, None)) - 0.66).abs() < 1e-9);
    }

    #[test]
    fn a_route_item_mid_log_reprices_the_turn_that_follows_it() {
        let items = vec![
            json!({"v": 1, "id": "r1", "capability": "default", "model": "claude-haiku-4-5"}),
            json!({"item": "route", "data": {"model": "claude-sonnet-5"}}),
            usage(1_000_000, 1_000_000),
        ];
        let handler = FakeHandler {
            answer: |_, _| ToolOutcome::Ok(Value::Null),
        };
        let prices = crate::prices::default_table();
        let report = replay(&items, &handler, &prices);
        assert_eq!(report.turns[0].cost_usd, Some(12.0));
    }

    #[test]
    fn a_call_the_log_never_recorded_a_result_for_reports_differed() {
        let items = vec![
            json!({"v": 1, "id": "r1", "capability": "default", "model": "claude-sonnet-5"}),
            assistant_with_tool_use("c1", "read_file", json!({})),
        ];
        let handler = FakeHandler {
            answer: |_, _| ToolOutcome::Ok(Value::String("done".to_string())),
        };
        let prices = crate::prices::default_table();
        let report = replay(&items, &handler, &prices);
        assert_eq!(report.turns.len(), 1, "an unclosed turn is still reported");
        assert_eq!(report.turns[0].tool_calls[0].verdict, Verdict::Differed);
    }

    #[test]
    fn report_lines_print_a_verdict_per_call_then_the_turns_priced_cost() {
        let report = ReplayReport {
            turns: vec![TurnReport {
                tool_calls: vec![ToolCallReport {
                    name: "list_dir".into(),
                    verdict: Verdict::Matched,
                }],
                cost_usd: Some(0.0042),
                provider: "anthropic".into(),
            }],
        };
        assert_eq!(
            report.lines(),
            vec![
                "list_dir: matched".to_string(),
                "turn 1: $0.0042".to_string()
            ]
        );
    }
}

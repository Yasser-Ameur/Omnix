//! `GET /sessions/{id}/usage`, a session's `usage` items
//! folded by model, by skill, by child agent and by MCP server, with the
//! cache's share, from the logs alone, no model call (Claude Code's
//! `/usage` attribution, code.claude.com/docs/en/costs, in Omnix's terms).
//!
//! A `usage` item counts under the model of the last `route` item before
//! it (a handoff's under none); a turn, its `user` item to its `turn.done`,
//! counts under each skill its `skill` calls (or the CLI's delegated
//! `Skill`) named and each MCP server whose `mcp__<server>__<tool>` it
//! called; every child agent session under this one, at any depth, counts
//! under its agent type. A fork counts from its last `fork` item on, as
//! its row does.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Value, json};

/// Summed token kinds and dollars, and how many `usage` items made them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Figure {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
    pub cost_usd: Option<f64>,
    pub turns: u64,
}

impl Figure {
    fn add(&mut self, data: &Value) {
        let n = |k: &str| data[k].as_u64().unwrap_or(0);
        self.input += n("input");
        self.output += n("output");
        self.cache_read += n("cache_read");
        self.cache_write += n("cache_write");
        self.reasoning += n("reasoning");
        if let Some(cost) = data["cost_usd"].as_f64() {
            self.cost_usd = Some(self.cost_usd.unwrap_or(0.0) + cost);
        }
        self.turns += 1;
    }

    fn merge(&mut self, other: &Figure) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.reasoning += other.reasoning;
        if let Some(cost) = other.cost_usd {
            self.cost_usd = Some(self.cost_usd.unwrap_or(0.0) + cost);
        }
        self.turns += other.turns;
    }

    fn tokens(&self) -> u64 {
        self.input + self.output
    }

    /// The share of the prompt the cache answered, floored, as the status
    /// line's `cache N% hit` reads it; `None` with nothing read.
    pub fn cache_hit(&self) -> Option<u64> {
        let prompt = self.input + self.cache_read + self.cache_write;
        (self.cache_read > 0 && prompt > 0).then(|| self.cache_read * 100 / prompt)
    }

    fn to_json(&self, key: &str, name: Value) -> Value {
        let mut v = json!({
            "input": self.input,
            "output": self.output,
            "cache_read": self.cache_read,
            "cache_write": self.cache_write,
            "reasoning": self.reasoning,
            "cost_usd": self.cost_usd,
            "turns": self.turns,
        });
        if !key.is_empty() {
            v[key] = name;
        }
        v
    }
}

/// One session's own folds: its total, and the figures by model, skill
/// and MCP server.
#[derive(Default)]
struct Own {
    total: Figure,
    by_model: BTreeMap<Option<String>, Figure>,
    by_skill: BTreeMap<String, Figure>,
    by_server: BTreeMap<String, Figure>,
}

/// The MCP server an exposed tool name belongs to: `mcp__<server>__<tool>`.
fn mcp_server(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    (!server.is_empty() && !tool.is_empty()).then_some(server)
}

/// The skill a call loads: the own loop's `skill` or the CLI's delegated
/// `Skill`, named by `input.skill`.
fn skill_of(data: &Value) -> Option<&str> {
    matches!(data["name"].as_str(), Some("skill" | "Skill"))
        .then(|| data["input"]["skill"].as_str())
        .flatten()
        .filter(|s| !s.is_empty())
}

/// Folds `items` (a log read whole, the header first).
fn fold(items: &[Value]) -> Own {
    let start = items
        .iter()
        .rposition(|i| i["item"] == "fork")
        .map_or(0, |at| at + 1);
    let mut own = Own::default();
    let mut model: Option<String> = None;
    // The turn in flight: its skills, its servers, and its usage so far.
    let mut skills: BTreeSet<String> = BTreeSet::new();
    let mut servers: BTreeSet<String> = BTreeSet::new();
    let mut turn = Figure::default();
    let close = |own: &mut Own,
                 skills: &mut BTreeSet<String>,
                 servers: &mut BTreeSet<String>,
                 turn: &mut Figure| {
        // A turn with no usage of its own (one a fork copied) adds no row.
        if turn.turns == 0 {
            skills.clear();
            servers.clear();
            return;
        }
        for s in std::mem::take(skills) {
            own.by_skill.entry(s).or_default().merge(turn);
        }
        for s in std::mem::take(servers) {
            own.by_server.entry(s).or_default().merge(turn);
        }
        *turn = Figure::default();
    };
    for (n, item) in items.iter().enumerate() {
        let data = &item["data"];
        match item["item"].as_str().unwrap_or_default() {
            "route" => model = data["model"].as_str().map(str::to_string),
            "user" if data["steer"] != true => {
                close(&mut own, &mut skills, &mut servers, &mut turn);
            }
            "tool.call" => {
                if let Some(skill) = skill_of(data) {
                    skills.insert(skill.to_string());
                }
                if let Some(server) = data["name"].as_str().and_then(mcp_server) {
                    servers.insert(server.to_string());
                }
            }
            "usage" if n >= start => {
                own.total.add(data);
                let under = (data["kind"] != "handoff").then(|| model.clone()).flatten();
                own.by_model.entry(under).or_default().add(data);
                if data["kind"] != "handoff" {
                    turn.add(data);
                }
            }
            "turn.done" => close(&mut own, &mut skills, &mut servers, &mut turn),
            _ => {}
        }
    }
    close(&mut own, &mut skills, &mut servers, &mut turn);
    own
}

/// Rows of `map`, most tokens first, each named under `key`.
fn rows<K: Clone>(
    map: &BTreeMap<K, Figure>,
    key: &str,
    name: impl Fn(&K) -> Value,
    extra: impl Fn(&K) -> Option<(&'static str, Value)>,
) -> Vec<Value> {
    let mut list: Vec<(&K, &Figure)> = map.iter().collect();
    list.sort_by_key(|f| std::cmp::Reverse(f.1.tokens()));
    list.into_iter()
        .map(|(k, f)| {
            let mut v = f.to_json(key, name(k));
            if let Some((field, value)) = extra(k) {
                v[field] = value;
            }
            v
        })
        .collect()
}

/// `GET /sessions/{id}/usage`'s body for `id` under `runs`, `rows` the
/// server's session rows (each child found by its `parent`); `None` when
/// the log cannot be read.
pub fn report(runs: &Path, id: &str, all_rows: &[Value]) -> Option<Value> {
    let items = omnix::log::read(&runs.join(id)).ok()?;
    let own = fold(&items);
    // Every child agent under `id`, at any depth, by its agent type.
    let mut by_agent: BTreeMap<String, (Figure, u64)> = BTreeMap::new();
    let mut frontier = vec![id.to_string()];
    let mut seen: BTreeSet<String> = BTreeSet::new();
    while let Some(parent) = frontier.pop() {
        for row in all_rows.iter().filter(|r| r["parent"] == parent.as_str()) {
            let Some(child) = row["id"].as_str() else {
                continue;
            };
            if !seen.insert(child.to_string()) {
                continue;
            }
            frontier.push(child.to_string());
            let agent = row["agent"]
                .as_str()
                .unwrap_or("general-purpose")
                .to_string();
            let Ok(child_items) = omnix::log::read(&runs.join(child)) else {
                continue;
            };
            let entry = by_agent.entry(agent).or_default();
            entry.0.merge(&fold(&child_items).total);
            entry.1 += 1;
        }
    }
    let agents: BTreeMap<String, Figure> = by_agent
        .iter()
        .map(|(k, (f, _))| (k.clone(), f.clone()))
        .collect();
    let mut total = own.total.to_json("", Value::Null);
    total["cache_hit"] = json!(own.total.cache_hit());
    Some(json!({
        "total": total,
        "by_model": rows_of_models(&own.by_model),
        "by_skill": rows(&own.by_skill, "skill", |k| json!(k), |_| None),
        "by_mcp_server": rows(&own.by_server, "server", |k| json!(k), |_| None),
        "by_agent": rows(&agents, "agent", |k| json!(k), |k| {
            by_agent.get(k).map(|(_, n)| ("sessions", json!(n)))
        }),
    }))
}

fn rows_of_models(map: &BTreeMap<Option<String>, Figure>) -> Vec<Value> {
    rows(map, "model", |k| json!(k), |_| None)
}

/// `GET /sessions/{id}/usage` past the route's prelude.
pub fn route(sessions: &crate::session::Sessions, runs: &Path, id: &str) -> crate::desk::Answer {
    match report(runs, id, &sessions.list_rows()) {
        Some(body) => (200, body),
        None => (404, json!({"error": "no such session"})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(kind: &str, data: Value) -> Value {
        json!({"item": kind, "data": data})
    }

    fn usage(input: u64) -> Value {
        item(
            "usage",
            json!({"input": input, "output": 1, "cache_read": 0, "cache_write": 0, "reasoning": 0}),
        )
    }

    #[test]
    fn an_exposed_mcp_name_names_its_server() {
        assert_eq!(mcp_server("mcp__github__list_issues"), Some("github"));
        assert_eq!(mcp_server("mcp__my-srv__a__b"), Some("my-srv"));
        assert_eq!(mcp_server("mcp__github"), None);
        assert_eq!(mcp_server("read_file"), None);
    }

    #[test]
    fn a_steer_stays_in_its_turn_and_a_fork_counts_from_its_marker() {
        let items = vec![
            json!({"v": 1}),
            usage(1000),
            item("fork", json!({"source": "x"})),
            item("user", json!({"text": "go"})),
            item(
                "tool.call",
                json!({"name": "skill", "input": {"skill": "ship"}}),
            ),
            item("user", json!({"text": "also", "steer": true})),
            usage(10),
            item("turn.done", json!({})),
        ];
        let own = fold(&items);
        assert_eq!(own.total.input, 10, "the copied usage is the source's");
        assert_eq!(own.by_skill["ship"].input, 10);
    }

    #[test]
    fn the_cache_share_is_floored_over_the_whole_prompt() {
        let f = Figure {
            input: 1,
            cache_read: 2,
            ..Figure::default()
        };
        assert_eq!(f.cache_hit(), Some(66));
        assert_eq!(Figure::default().cache_hit(), None);
        let unread = Figure {
            input: 5,
            ..Figure::default()
        };
        assert_eq!(unread.cache_hit(), None, "no share when nothing was read");
    }
}

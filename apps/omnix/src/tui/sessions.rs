//! Sessions in the terminal client: `/sessions` with pins first, an
//! unread mark and the archived filter, `/usage`'s table, the usage limit
//! wait's notice and the status line's `cache N% hit`, read off the items
//! the stream carries beside the transcript's own (`Side`).

use serde_json::Value;

/// What the stream carries for this module rather than the transcript: a
/// usage limit wait starting or ending, and a turn's cache share.
#[derive(Debug, Clone, PartialEq)]
pub enum Side {
    /// `turn.waiting`: the turn waits until `until`, unix seconds.
    Waiting { until: i64 },
    /// `turn.resumed`: the wait ended.
    Resumed,
    /// A turn's `usage`: its cache share, floored, `None` with no cache
    /// read.
    Cache(Option<u64>),
}

impl Side {
    /// One from a stream frame's type and data, `None` for every other.
    pub fn parse(event: &str, data: &str) -> Option<Side> {
        let value: Value = serde_json::from_str(data).ok()?;
        match event {
            "turn.waiting" => Some(Side::Waiting {
                until: value["until"].as_i64()?,
            }),
            "turn.resumed" => Some(Side::Resumed),
            // A handoff's call is the session's, never a turn's.
            "usage" if value["kind"] != "handoff" => Some(Side::Cache(cache_hit(&value))),
            _ => None,
        }
    }
}

/// A `usage` item's cache share, `docs/omnix.md` 4.10's rule: the floor of
/// `cache_read` times 100 over `input + cache_read + cache_write`, `None`
/// when nothing was read from the cache.
pub fn cache_hit(usage: &Value) -> Option<u64> {
    let n = |k: &str| usage[k].as_u64().unwrap_or(0);
    let prompt = n("input") + n("cache_read") + n("cache_write");
    (n("cache_read") > 0 && prompt > 0).then(|| n("cache_read") * 100 / prompt)
}

/// A countdown in the clients' words: `2h 5m` from an hour on, `5m 10s`
/// under it, `40s` under a minute.
pub fn countdown(secs: i64) -> String {
    let secs = secs.max(0);
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

/// The wait's notice, formatted when it is drawn: when the limit resets,
/// local time, and how long that is from `now`.
pub fn wait_text(until: i64, now: i64) -> String {
    let at = chrono::DateTime::from_timestamp(until, 0)
        .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_else(|| "?".into());
    format!(
        "Waiting for the usage limit to reset at {at} (in {}). /continue tries now, Esc stops.",
        countdown(until - now)
    )
}

/// `/sessions` (`docs/omnix.md` 4.11): the ten most recent of the rows
/// asked for (`GET /sessions` or, for `/sessions archived`, its archived
/// rows), pinned ones first, then newest first, since the one a user
/// typing `/resume` is after is almost always among them, one `id
/// capability model cost started` line each, `*` before an unread row and
/// `^` before a pinned one.
pub fn format_sessions(sessions: &[Value]) -> String {
    if sessions.is_empty() {
        return "no sessions yet".to_string();
    }
    // Off the wire oldest first (`serve.rs` sorts by id): newest first,
    // pins ahead, the sort stable so pins keep that order too.
    let mut rows: Vec<&Value> = sessions.iter().rev().collect();
    rows.sort_by_key(|s| s["pinned"] != true);
    rows.iter()
        .take(10)
        .map(|s| {
            let mark = format!(
                "{}{}",
                if s["unread"] == true { "*" } else { "" },
                if s["pinned"] == true { "^" } else { "" }
            );
            let id = s["id"].as_str().unwrap_or("?");
            let capability = s["capability"].as_str().unwrap_or("?");
            let model = s["model"].as_str().unwrap_or("?");
            let cost = s["cost_usd"]
                .as_f64()
                .map(|c| format!("${c:.4}"))
                .unwrap_or_else(|| "$?".to_string());
            let started_at = s["started_at"].as_str().unwrap_or("?");
            let mark = if mark.is_empty() {
                String::new()
            } else {
                format!("{mark} ")
            };
            format!("{mark}{id}  {capability}  {model}  {cost}  {started_at}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A repository or filter as the shared matcher reads it: backslashes as
/// slashes, no trailing slash, lower case.
fn norm_repo(text: &str) -> String {
    text.replace('\\', "/").trim_end_matches('/').to_lowercase()
}

/// Whether a session row belongs to the repository a
/// `/sessions <repo>` filter names. A row's repository is its worktree's
/// `repo`, else its `cwd`; the filter, trimmed, matches as a substring of
/// it; an empty filter matches every row. The desktop's `repoMatches` runs
/// the same cases (`repo_filter_cases.json`).
pub fn repo_matches(row: &Value, filter: &str) -> bool {
    let want = norm_repo(filter.trim());
    if want.is_empty() {
        return true;
    }
    row["worktree"]["repo"]
        .as_str()
        .or_else(|| row["cwd"].as_str())
        .is_some_and(|repo| norm_repo(repo).contains(&want))
}

/// `/sessions <repo>`: the rows `repo_matches`, listed as `/sessions` lists.
pub fn format_sessions_in(sessions: &[Value], filter: &str) -> String {
    let kept: Vec<Value> = sessions
        .iter()
        .filter(|s| repo_matches(s, filter))
        .cloned()
        .collect();
    if kept.is_empty() {
        return format!("no sessions in {}", filter.trim());
    }
    format_sessions(&kept)
}

/// The doctor's last run folder sweep in one line, the desktop's words
/// (`retentionLine`, `retention_line_cases.json`): `retention` is
/// `GET /doctor`'s field, null before a sweep.
pub fn retention_line(retention: &Value) -> String {
    let Some(sweep) = retention.as_object() else {
        return "Last run folder sweep: none yet".to_string();
    };
    let plural = |n: u64, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let bytes = sweep.get("bytes").and_then(Value::as_u64).unwrap_or(0);
    // One decimal, floored in both clients (a tie such as 1280 bytes reads
    // 1.2 KB in each, never 1.3 in one).
    let tenths = |unit: u64| {
        let t = bytes as u128 * 10 / unit as u128;
        format!("{}.{}", t / 10, t % 10)
    };
    let size = match bytes {
        0..=1023 => format!("{bytes} B"),
        1024..=1_048_575 => format!("{} KB", tenths(1024)),
        1_048_576..=1_073_741_823 => format!("{} MB", tenths(1_048_576)),
        _ => format!("{} GB", tenths(1_073_741_824)),
    };
    let when = sweep
        .get("at")
        .and_then(Value::as_i64)
        .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
        .map_or("?".to_string(), |d| {
            d.format("%Y-%m-%d %H:%M UTC").to_string()
        });
    let kept = sweep
        .get("kept")
        .and_then(Value::as_array)
        .map_or(0, Vec::len) as u64;
    format!(
        "Last run folder sweep: {}, {size} freed, {} kept, {when}",
        plural(
            sweep.get("deleted").and_then(Value::as_u64).unwrap_or(0),
            "folder",
            "folders"
        ),
        plural(kept, "worktree", "worktrees"),
    )
}

/// `/usage`: `GET /sessions/{id}/usage` as lines, the total first, then
/// each fold that has a row.
pub fn usage_table(body: &Value) -> String {
    let figure = |f: &Value| {
        let cost = f["cost_usd"]
            .as_f64()
            .map(|c| format!("${c:.4}"))
            .unwrap_or_else(|| "plan".to_string());
        format!(
            "in {} out {} cache read {} write {}  {cost}",
            f["input"].as_u64().unwrap_or(0),
            f["output"].as_u64().unwrap_or(0),
            f["cache_read"].as_u64().unwrap_or(0),
            f["cache_write"].as_u64().unwrap_or(0),
        )
    };
    let total = &body["total"];
    let mut lines = vec![format!("usage: {}", figure(total))];
    if let Some(hit) = total["cache_hit"].as_u64() {
        lines[0].push_str(&format!("  cache {hit}% hit"));
    }
    for (list, key, title) in [
        ("by_model", "model", "by model"),
        ("by_skill", "skill", "by skill"),
        ("by_agent", "agent", "by agent"),
        ("by_mcp_server", "server", "by MCP server"),
    ] {
        let rows = body[list].as_array().cloned().unwrap_or_default();
        if rows.is_empty() {
            continue;
        }
        lines.push(format!("{title}:"));
        for row in rows {
            let name = row[key].as_str().unwrap_or("other");
            lines.push(format!("  {name}  {}", figure(&row)));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The cases the desktop's sidebar runs too.
    #[test]
    fn every_shared_repo_case_matches_or_not_as_the_fixture_says() {
        let cases: Vec<Value> =
            serde_json::from_str(include_str!("repo_filter_cases.json")).unwrap();
        let wrong: Vec<&str> = cases
            .iter()
            .filter(|c| {
                repo_matches(&c["row"], c["filter"].as_str().unwrap()) != (c["matches"] == true)
            })
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    #[test]
    fn a_repo_filter_lists_the_matching_rows_and_names_an_empty_answer() {
        let rows = vec![
            json!({"id": "s1", "cwd": "/work/alpha"}),
            json!({"id": "s2", "cwd": "/work/beta"}),
        ];
        let text = format_sessions_in(&rows, "alpha");
        assert!(text.starts_with("s1 "), "{text}");
        assert!(!text.contains("s2"), "{text}");
        assert_eq!(format_sessions_in(&rows, " gamma "), "no sessions in gamma");
    }

    #[test]
    fn every_shared_retention_case_reads_as_the_fixture_says() {
        let cases: Vec<Value> =
            serde_json::from_str(include_str!("retention_line_cases.json")).unwrap();
        for c in cases {
            let record = if c["retention"] == "absent" {
                Value::Null
            } else {
                c["retention"].clone()
            };
            assert_eq!(
                retention_line(&record),
                c["line"].as_str().unwrap(),
                "{}",
                c["name"]
            );
        }
    }

    #[test]
    fn an_empty_list_reads_as_no_sessions_yet() {
        assert_eq!(format_sessions(&[]), "no sessions yet");
    }

    #[test]
    fn rows_print_newest_first_with_a_dollar_cost_and_a_placeholder_for_none() {
        let sessions = vec![
            json!({"id": "s1", "capability": "chat", "model": "claude-sonnet-5", "cost_usd": 0.0042, "started_at": "t1"}),
            json!({"id": "s2", "capability": "chat", "model": null, "cost_usd": null, "started_at": "t2"}),
        ];
        let text = format_sessions(&sessions);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "s2  chat  ?  $?  t2");
        assert_eq!(lines[1], "s1  chat  claude-sonnet-5  $0.0042  t1");
    }

    #[test]
    fn only_the_ten_most_recent_rows_are_kept() {
        let sessions: Vec<_> = (0..15)
            .map(|i| json!({"id": format!("s{i}"), "capability": "chat", "model": "m", "cost_usd": 0.0, "started_at": "t"}))
            .collect();
        let text = format_sessions(&sessions);
        assert_eq!(text.lines().count(), 10);
        assert!(text.starts_with("s14 "));
    }

    #[test]
    fn pins_come_first_and_an_unread_row_is_starred() {
        let row = |id: &str, pinned: bool, unread: bool| json!({"id": id, "capability": "c", "model": "m", "cost_usd": 0.0, "started_at": "t", "pinned": pinned, "unread": unread});
        let sessions = vec![
            row("old-pin", true, false),
            row("a", false, true),
            row("b", false, false),
            row("new-pin", true, true),
        ];
        let lines: Vec<String> = format_sessions(&sessions)
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(lines[0], "*^ new-pin  c  m  $0.0000  t");
        assert_eq!(lines[1], "^ old-pin  c  m  $0.0000  t");
        assert_eq!(lines[2], "b  c  m  $0.0000  t");
        assert_eq!(lines[3], "* a  c  m  $0.0000  t");
    }

    #[test]
    fn the_cache_share_and_the_countdown_read_as_the_contract_says() {
        assert_eq!(
            cache_hit(&json!({"input": 100, "cache_read": 300, "cache_write": 100})),
            Some(60)
        );
        assert_eq!(cache_hit(&json!({"input": 100, "cache_read": 0})), None);
        assert_eq!(countdown(2 * 3600 + 5 * 60 + 9), "2h 5m");
        assert_eq!(countdown(5 * 60 + 10), "5m 10s");
        assert_eq!(countdown(40), "40s");
        assert_eq!(countdown(-3), "0s");
        let now = 1_700_000_000;
        assert!(wait_text(now + 3725, now).contains("(in 1h 2m)"));
    }

    #[test]
    fn the_stream_items_this_module_reads() {
        assert_eq!(
            Side::parse("turn.waiting", r#"{"until": 9, "reason": "usage_limit"}"#),
            Some(Side::Waiting { until: 9 })
        );
        assert_eq!(
            Side::parse("turn.resumed", r#"{"by": "reset"}"#),
            Some(Side::Resumed)
        );
        assert_eq!(
            Side::parse("usage", r#"{"input": 1, "cache_read": 3}"#),
            Some(Side::Cache(Some(75)))
        );
        assert_eq!(
            Side::parse("usage", r#"{"input": 1, "kind": "handoff"}"#),
            None
        );
        assert_eq!(Side::parse("text.delta", r#"{"text": "x"}"#), None);
    }

    #[test]
    fn the_usage_table_lists_the_total_then_each_fold() {
        let body = json!({
            "total": {"input": 10, "output": 2, "cache_read": 30, "cache_write": 0, "cost_usd": 0.5, "cache_hit": 75},
            "by_model": [{"model": "claude-a", "input": 10, "output": 2, "cache_read": 30, "cache_write": 0, "cost_usd": 0.5}],
            "by_skill": [],
            "by_agent": [{"agent": "scout", "input": 1, "output": 1, "cache_read": 0, "cache_write": 0, "cost_usd": null}],
            "by_mcp_server": [],
        });
        let text = usage_table(&body);
        assert!(
            text.starts_with("usage: in 10 out 2 cache read 30 write 0  $0.5000  cache 75% hit"),
            "{text}"
        );
        assert!(text.contains("by model:\n  claude-a"), "{text}");
        assert!(
            text.contains("by agent:\n  scout  in 1 out 1 cache read 0 write 0  plan"),
            "{text}"
        );
        assert!(!text.contains("by skill"), "{text}");
    }
}

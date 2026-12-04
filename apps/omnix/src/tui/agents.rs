//! The terminal's lines for agents (`docs/omnix.md` 4.10's
//! Child agents and Events): a child's branch and changed files, a checked
//! answer, a batch's tally, a best of N's start line and its compare table.
//! Each is plain text the transcript draws as it draws any notice or result
//! summary, never raw JSON.

use serde_json::Value;

/// What a child's result adds after its reply: ` (branch omnix/x, 2 files
/// changed)` for a child in a worktree, ` (answer checked)` for one whose
/// answer matched its `output_schema`; empty for neither.
pub fn branch_suffix(value: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(branch) = value["branch"].as_str() {
        let n = value["changed_files"].as_array().map_or(0, Vec::len);
        let files = if n == 1 { "file" } else { "files" };
        parts.push(format!("branch {branch}, {n} {files} changed"));
    }
    if !value["output"].is_null() {
        parts.push("answer checked".to_string());
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join("; "))
    }
}

/// A `spawn_agent` or `agent_fork` result in one line: a batch's tally,
/// `3 agents: 2 answered, 1 failed`, or one child's `Agent replied: <first
/// line>` with its branch; `None` for any other tool, or an error result
/// (drawn as any error).
pub fn spawn_summary(name: &str, is_error: bool, content: &str) -> Option<String> {
    let name = name.strip_prefix("mcp__omnix__").unwrap_or(name);
    if is_error || !matches!(name, "spawn_agent" | "agent_fork") {
        return None;
    }
    let value: Value = serde_json::from_str(content).ok()?;
    if let Some(tasks) = value["tasks"].as_array() {
        let failed = tasks.iter().filter(|t| t["error"].is_string()).count();
        let n = tasks.len();
        let agents = if n == 1 { "agent" } else { "agents" };
        return Some(format!(
            "{n} {agents}: {} answered, {failed} failed",
            n - failed
        ));
    }
    let first = value["text"]
        .as_str()
        .and_then(|t| t.lines().find(|l| !l.trim().is_empty()))?;
    Some(format!(
        "Agent replied: {}{}",
        first.trim(),
        branch_suffix(&value)
    ))
}

/// A `best_of` item's line: `Best of 3 running: m, m, run 3`.
pub fn best_of_line(value: &Value) -> String {
    let runs = value["runs"].as_array().cloned().unwrap_or_default();
    let names: Vec<String> = runs
        .iter()
        .enumerate()
        .map(|(i, r)| match r["model"].as_str() {
            Some(m) => m.to_string(),
            None => format!("run {}", i + 1),
        })
        .collect();
    format!("Best of {} running: {}", runs.len(), names.join(", "))
}

/// A `best_of.result` item as a table, one row per run, numbered for
/// `/apply <n>`: model, branch, files, `+added -removed`, cost and the
/// run's one line summary.
pub fn compare_table(value: &Value) -> String {
    let runs = value["runs"].as_array().cloned().unwrap_or_default();
    let rows: Vec<[String; 7]> = runs
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let files = r["changed_files"].as_array().map_or(0, Vec::len);
            let cost = r["cost_usd"]
                .as_f64()
                .map_or("plan".to_string(), |c| format!("${c:.2}"));
            [
                format!("{}", i + 1),
                r["model"].as_str().unwrap_or("route").to_string(),
                r["branch"].as_str().unwrap_or("no worktree").to_string(),
                format!("{files} files"),
                format!(
                    "+{} -{}",
                    r["added"].as_u64().unwrap_or(0),
                    r["removed"].as_u64().unwrap_or(0)
                ),
                cost,
                r["summary"].as_str().unwrap_or("no reply").to_string(),
            ]
        })
        .collect();
    let head = ["#", "model", "branch", "files", "size", "cost", "summary"].map(String::from);
    let mut widths = [0usize; 6];
    for row in std::iter::once(&head).chain(&rows) {
        for (w, cell) in widths.iter_mut().zip(row.iter()) {
            *w = (*w).max(cell.chars().count());
        }
    }
    let line = |row: &[String; 7]| {
        let mut out = String::new();
        for (cell, w) in row.iter().zip(widths) {
            out.push_str(&format!("{cell:<w$}  "));
        }
        out.push_str(&row[6]);
        out
    };
    let mut out = vec![format!(
        "Best of {} compared; /apply <#> brings one onto its base",
        rows.len()
    )];
    out.push(line(&head));
    out.extend(rows.iter().map(line));
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_childs_result_names_its_branch_and_files_and_a_batch_is_tallied() {
        let one = json!({"child_id": "c", "text": "done\nmore", "branch": "omnix/c", "changed_files": ["a.rs"], "output": {"ok": true}});
        assert_eq!(
            spawn_summary("spawn_agent", false, &one.to_string()).unwrap(),
            "Agent replied: done (branch omnix/c, 1 file changed; answer checked)"
        );
        let batch =
            json!({"tasks": [{"child_id": "a", "text": "x"}, {"child_id": null, "error": "cap"}]});
        assert_eq!(
            spawn_summary("spawn_agent", false, &batch.to_string()).unwrap(),
            "2 agents: 1 answered, 1 failed"
        );
        assert_eq!(spawn_summary("read_file", false, "{}"), None);
        assert_eq!(branch_suffix(&json!({"text": "x"})), "");
    }

    #[test]
    fn a_best_of_reads_as_a_line_and_its_result_as_a_numbered_table() {
        let started = json!({"runs": [{"id": "a", "model": "m1"}, {"id": "b", "model": null}]});
        assert_eq!(best_of_line(&started), "Best of 2 running: m1, run 2");
        let result = json!({"runs": [
            {"id": "a", "model": "m1", "branch": "omnix/a", "changed_files": ["x.rs", "y.rs"], "added": 12, "removed": 3, "cost_usd": 0.4, "summary": "Fixed it"},
            {"id": "b", "model": "m2", "branch": "omnix/b", "changed_files": [], "added": 0, "removed": 0, "cost_usd": null, "summary": null},
        ]});
        let table = compare_table(&result);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[2].starts_with("1  m1     omnix/a"), "{table}");
        assert!(lines[2].contains("2 files") && lines[2].contains("+12 -3"));
        assert!(lines[2].contains("$0.40") && lines[2].ends_with("Fixed it"));
        assert!(lines[3].contains("plan") && lines[3].ends_with("no reply"));
    }
}

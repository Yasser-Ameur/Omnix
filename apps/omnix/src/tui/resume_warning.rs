//! The warning (Claude Code 2.1.304's warning before resuming an
//! inactive conversation): a send on a session whose row carries a
//! `resume_warn_at` already past asks first, resume anyway or start fresh.
//! The server decides which rows carry one (`[server] resume_warn_mins`,
//! `resume_warn_tokens`, a `claude_code` or `codex` route); this is the
//! client's half, and the desktop's copy in `ui/js/resume.js` runs the same
//! cases (`resume_warning_cases.json`).

use serde_json::{Value, json};

/// The body of the session to start fresh in (`POST /sessions`: the row's
/// route and folder) when `row` says a send at `now` should ask first,
/// else `None`. The turn itself carries the mode and the pins.
pub fn fresh(row: &Value, now: i64) -> Option<Value> {
    let at = row["resume_warn_at"].as_i64()?;
    (now > at).then(|| {
        json!({
            // `"?"` is the row's placeholder for a log with no header.
            "capability": row["capability"].as_str().filter(|c| *c != "?").unwrap_or("default"),
            "cwd": row["cwd"],
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_shared_case_asks_or_not_as_the_fixture_says() {
        let cases: Vec<Value> =
            serde_json::from_str(include_str!("resume_warning_cases.json")).unwrap();
        let wrong: Vec<&str> = cases
            .iter()
            .filter(|c| {
                let want = (!c["fresh"].is_null()).then(|| c["fresh"].clone());
                fresh(&c["row"], c["now"].as_i64().unwrap()) != want
            })
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert!(wrong.is_empty(), "{wrong:?}");
    }
}

//! Esc Esc backtrack and `/rewind` (`docs/omnix.md` 4.10's
//! "Terminal client"), read off a session's paged log (`GET
//! /sessions/{id}/log`, every row as written): the messages a fork can cut
//! before, and the turns whose files an undo can write back. A fork's
//! `at_item` counts `GET /sessions/{id}`'s array, the header first and a
//! run of deltas one item (`omnix::log::merged_ends`), as `/fork <n>`
//! counts it. Codex's backtrack (`tui/src/app_backtrack.rs`) forks before a
//! chosen prompt and puts it back in the composer; Claude Code's `/rewind`
//! also offers the code; both ideas, this client's code.

use serde_json::Value;

/// One message a fork can cut before: `at` the fork's `at_item`, `text`
/// the message put back in the composer.
#[derive(Debug, Clone, PartialEq)]
pub struct Cut {
    pub at: u64,
    pub text: String,
}

/// Every `user` item with text, newest first.
pub fn messages(items: &[Value]) -> Vec<Cut> {
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| item["item"] == "user")
        .filter_map(|(i, item)| {
            let text = item["data"]["text"].as_str()?;
            Some(Cut {
                at: omnix::log::merged_ends(&items[..i]).len() as u64,
                text: text.to_string(),
            })
        })
        .rev()
        .collect()
}

/// One turn `/rewind` offers.
#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    /// Where a fork cuts: just before the turn's own `user` item.
    pub cut: Cut,
    /// The turn's id when its last `checkpoint.files` named a file.
    pub id: Option<String>,
    /// How many files it changed.
    pub files: usize,
    /// The turns a code rewind undoes, newest first: this one and every
    /// later one whose files are not undone already.
    pub undo: Vec<String>,
}

/// The session's turns, newest first. A turn starts at the first `user`
/// item after the last `turn.done` or `fork` (a steer inside a turn is part
/// of it); its id and files come from the last `checkpoint.files` before
/// the next turn starts, and whether its files are undone from the last
/// `undo` or `redo` naming it anywhere in the log.
pub fn turns(items: &[Value]) -> Vec<Turn> {
    let mut starts: Vec<(usize, Cut)> = Vec::new();
    let mut open = false;
    for (i, item) in items.iter().enumerate() {
        match item["item"].as_str() {
            Some("turn.done" | "fork") => open = false,
            Some("user") if !open => {
                open = true;
                starts.push((
                    i,
                    Cut {
                        at: omnix::log::merged_ends(&items[..i]).len() as u64,
                        text: item["data"]["text"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                    },
                ));
            }
            _ => {}
        }
    }
    let undone = |turn: &str| {
        items
            .iter()
            .rev()
            .find(|i| {
                matches!(i["item"].as_str(), Some("undo" | "redo")) && i["data"]["turn"] == turn
            })
            .is_some_and(|i| i["item"] == "undo")
    };
    let mut out: Vec<Turn> = Vec::new();
    for (n, (start, cut)) in starts.iter().enumerate() {
        let end = starts.get(n + 1).map_or(items.len(), |(s, _)| *s);
        let last = items[*start..end]
            .iter()
            .rev()
            .find(|i| i["item"] == "checkpoint.files");
        let files = last
            .and_then(|i| i["data"]["files"].as_array())
            .map_or(0, Vec::len);
        let id = last
            .filter(|_| files > 0)
            .and_then(|i| i["data"]["turn"].as_str())
            .map(String::from);
        out.push(Turn {
            cut: cut.clone(),
            id,
            files,
            undo: Vec::new(),
        });
    }
    // Newest first, each turn's undo list holding itself and every later
    // turn with files not undone yet.
    let mut later: Vec<String> = Vec::new();
    for turn in out.iter_mut().rev() {
        if let Some(id) = &turn.id
            && !undone(id)
            && !later.contains(id)
        {
            later.push(id.clone());
        }
        turn.undo = later.clone();
    }
    out.reverse();
    out
}

/// Esc Esc's picker over `items`, each message with how far back it is;
/// `None` when the session has no message.
pub fn backtrack_picker(items: &[Value]) -> Option<crate::tui::app::Picker<Cut>> {
    let cuts = messages(items);
    if cuts.is_empty() {
        return None;
    }
    let notes = (1..=cuts.len())
        .map(|n| match n {
            1 => "the last message".to_string(),
            n => format!("{n} messages back"),
        })
        .collect();
    let rows = cuts.into_iter().map(|c| (label(&c.text), c)).collect();
    Some(crate::tui::app::Picker::new("edit a previous message", rows).with_notes(notes))
}

/// `/rewind`'s turn picker over `items`, each turn with the files it
/// changed; `None` when the session has no turn.
pub fn rewind_picker(items: &[Value]) -> Option<crate::tui::app::Picker<Turn>> {
    let all = turns(items);
    if all.is_empty() {
        return None;
    }
    let notes = all
        .iter()
        .map(|t| match t.files {
            0 => "changed no files".to_string(),
            1 => "changed 1 file".to_string(),
            n => format!("changed {n} files"),
        })
        .collect();
    let rows = all.into_iter().map(|t| (label(&t.cut.text), t)).collect();
    Some(crate::tui::app::Picker::new("rewind to a turn", rows).with_notes(notes))
}

/// A picker row's text: the message's first line cut to 60 characters.
pub fn label(text: &str) -> String {
    cut_to(text.lines().next().unwrap_or_default().trim(), 60)
}

/// `text` cut to `max` characters with an ellipsis.
pub fn cut_to(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{head}\u{2026}")
    } else {
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn log() -> Vec<Value> {
        let rows = [
            json!({"item": "session", "data": {}}),
            json!({"item": "user", "data": {"text": "first"}}),
            json!({"item": "text.delta", "data": {"text": "a"}}),
            json!({"item": "text.delta", "data": {"text": "b"}}),
            json!({"item": "checkpoint.files", "data": {"turn": "t1", "files": ["a.rs"]}}),
            json!({"item": "turn.done", "data": {}}),
            json!({"item": "user", "data": {"text": "second\nmore"}}),
            json!({"item": "user", "data": {"text": "a steer", "steer": true}}),
            json!({"item": "checkpoint.files", "data": {"turn": "t2", "files": []}}),
            json!({"item": "turn.done", "data": {}}),
            json!({"item": "user", "data": {"text": "third"}}),
            json!({"item": "checkpoint.files", "data": {"turn": "t3", "files": ["b.rs", "c.rs"]}}),
            json!({"item": "turn.done", "data": {}}),
            json!({"item": "undo", "data": {"turn": "t3", "files": ["b.rs", "c.rs"]}}),
        ];
        rows.into_iter()
            .enumerate()
            .map(|(i, mut row)| {
                row["seq"] = json!(i + 1);
                row
            })
            .collect()
    }

    /// Esc Esc lists every message newest first, a steer included, each
    /// cut just before it in the merged array.
    #[test]
    fn messages_list_every_user_item_newest_first_cut_before_it() {
        let cuts = messages(&log());
        let texts: Vec<&str> = cuts.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, ["third", "a steer", "second\nmore", "first"]);
        // header, session, first, merged deltas, checkpoint.files,
        // turn.done: the second message's cut is 5.
        assert_eq!(cuts[2].at, 5);
        assert_eq!(cuts[3].at, 1);
    }

    /// `/rewind` lists turns, a steer inside one never starting another;
    /// a code rewind undoes the turn and every later one not undone.
    #[test]
    fn turns_carry_their_files_and_what_a_code_rewind_undoes() {
        let all = turns(&log());
        assert_eq!(all.len(), 3);
        assert_eq!(all[2].cut.text, "first");
        assert_eq!(all[2].cut.at, 1);
        assert_eq!((all[2].id.as_deref(), all[2].files), (Some("t1"), 1));
        assert_eq!(all[1].id, None, "no file changed");
        assert_eq!(all[1].cut.text, "second\nmore", "a steer starts no turn");
        assert_eq!(all[0].files, 2);
        // t3 is undone already, so rewinding to it undoes nothing more.
        assert!(all[0].undo.is_empty());
        assert_eq!(all[2].undo, ["t1"]);
        let mut redone = log();
        redone.push(json!({"item": "redo", "data": {"turn": "t3", "files": []}}));
        assert_eq!(turns(&redone)[2].undo, ["t3", "t1"]);
        assert_eq!(
            label(&format!("{}\nrest", "y".repeat(70))),
            format!("{}\u{2026}", "y".repeat(60))
        );
    }
}

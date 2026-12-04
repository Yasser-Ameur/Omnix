//! A session's run log written out as Claude Code's JSONL transcript, the
//! file a hook reads through `transcript_path`. A hook written
//! for Claude Code parses its records: a `user` record per prompt, an
//! `assistant` record whose `message.content` holds `text` and `tool_use`
//! blocks under Claude Code's tool names and input shapes, and a `user`
//! record per `tool_result`. A Stop or PostToolUse hook written for Claude
//! Code reads exactly those.
//!
//! The file sits beside the log (`<run>/transcript.jsonl`) and only grows:
//! each record comes from one log item alone, so the text for a longer log
//! extends the text for a shorter one, and a write appends what the file
//! lacks. A hook reading the file while another call's hook writes it never
//! sees it cut short.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Value, json};

use super::permissions::claude_tool_inputs;

pub const FILE_NAME: &str = "transcript.jsonl";

/// Writers of every transcript in this process take turns: two calls of one
/// batch fire their hooks at once.
static WRITING: Mutex<()> = Mutex::new(());

/// Brings `<log_dir>/transcript.jsonl` up to date with `log_dir`'s log and
/// returns its path; `None` when the log cannot be read or the file cannot
/// be written, so the hook runs without the field rather than not at all.
pub fn write(log_dir: &Path, session_id: &str, cwd: &Path) -> Option<PathBuf> {
    let items = crate::log::read(log_dir).ok()?;
    let text = render(&items, session_id, cwd);
    let path = log_dir.join(FILE_NAME);
    let _guard = WRITING.lock().unwrap_or_else(|p| p.into_inner());
    let have = std::fs::read(&path).unwrap_or_default();
    if text.as_bytes().starts_with(&have) {
        if have.len() < text.len() {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut f| f.write_all(&text.as_bytes()[have.len()..]))
                .ok()?;
        } else if !path.exists() {
            std::fs::write(&path, "").ok()?;
        }
    } else {
        // A log that is not an extension of what was written (a fork's
        // folder reused, a hand edit): written whole again.
        std::fs::write(&path, &text).ok()?;
    }
    Some(path)
}

/// The transcript text for `items`, one JSON record per line.
pub fn render(items: &[Value], session_id: &str, cwd: &Path) -> String {
    let mut out = String::new();
    let mut parent: Option<String> = None;
    for (index, item) in items.iter().enumerate() {
        let Some((kind, message)) = record(item, cwd) else {
            continue;
        };
        let uuid = format!("{session_id}-{index}");
        let line = json!({
            "type": kind,
            "message": message,
            "uuid": uuid,
            "parentUuid": parent,
            "sessionId": session_id,
            "cwd": cwd.display().to_string(),
            "isSidechain": false,
        });
        out.push_str(&line.to_string());
        out.push('\n');
        parent = Some(uuid);
    }
    out
}

/// The record one log item stands for, if any: its type and message.
fn record(item: &Value, cwd: &Path) -> Option<(&'static str, Value)> {
    let data = &item["data"];
    match item["item"].as_str()? {
        "user" => Some((
            "user",
            json!({"role": "user", "content": data["text"].as_str()?}),
        )),
        "assistant" => {
            let content: Vec<Value> = data["content"]
                .as_array()?
                .iter()
                .flat_map(|block| assistant_block(block, cwd))
                .collect();
            (!content.is_empty()).then(|| {
                (
                    "assistant",
                    json!({"role": "assistant", "content": content}),
                )
            })
        }
        // A step the vendor CLI took itself is logged under its own name
        // and input only as a `tool.call`; the loop's own calls sit in the
        // `assistant` item above.
        "tool.call" if data["delegated"] == true => Some((
            "assistant",
            json!({"role": "assistant", "content": [{
                "type": "tool_use",
                "id": data["id"],
                "name": data["name"],
                "input": data["input"],
            }]}),
        )),
        "tool.result" => {
            let content = match &data["content"] {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            Some((
                "user",
                json!({"role": "user", "content": [{
                    "type": "tool_result",
                    "tool_use_id": data["id"],
                    "content": content,
                    "is_error": data["is_error"].as_bool().unwrap_or(false),
                }]}),
            ))
        }
        _ => None,
    }
}

/// An assistant block as Claude Code writes it: text as is, a tool call as
/// the Claude Code calls it stands for (a patch is one `Write` or `Edit`
/// per file, all under the call's id), reasoning left out.
fn assistant_block(block: &Value, cwd: &Path) -> Vec<Value> {
    match block["type"].as_str() {
        Some("text") => vec![json!({"type": "text", "text": block["text"]})],
        Some("tool_use") => {
            let name = block["name"].as_str().unwrap_or_default();
            claude_tool_inputs(name, &block["input"], cwd)
                .into_iter()
                .map(|(name, input)| {
                    json!({"type": "tool_use", "id": block["id"], "name": name, "input": input})
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(kind: &str, data: Value) -> Value {
        json!({"item": kind, "data": data})
    }

    fn log(dir: &Path, items: &[Value]) {
        let text: String = items.iter().map(|i| format!("{i}\n")).collect();
        std::fs::write(dir.join("log.jsonl"), text).unwrap();
    }

    /// A patch reads as Claude Code's Write with an absolute `file_path`,
    /// a read as Read, each result as a `tool_result` under its call's id:
    /// what a Stop hook written for Claude Code looks for.
    #[test]
    fn the_log_reads_as_claude_codes_records() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let patch = "*** Begin Patch\n*** Add File: notes.txt\n+hi\n*** End Patch\n";
        let items = [
            json!({"v": 1, "id": "s"}),
            item("user", json!({"text": "write it"})),
            item(
                "assistant",
                json!({"role": "assistant", "content": [
                    {"type": "text", "text": "ok"},
                    {"type": "reasoning", "raw": {}},
                    {"type": "tool_use", "id": "t1", "name": "apply_patch", "input": {"patch": patch}},
                    {"type": "tool_use", "id": "t2", "name": "read_file", "input": {"path": "a.txt"}},
                ]}),
            ),
            item(
                "tool.call",
                json!({"id": "t1", "name": "apply_patch", "input": {}}),
            ),
            item(
                "tool.result",
                json!({"id": "t1", "is_error": false, "content": {"applied": ["notes.txt"]}}),
            ),
            item(
                "tool.call",
                json!({"id": "c1", "name": "Bash", "input": {"command": "ls"}, "delegated": true}),
            ),
        ];
        let text = render(&items, "s", cwd);
        let records: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(records.len(), 4, "{text}");
        assert_eq!(records[0]["type"], "user");
        assert_eq!(records[0]["message"]["content"], "write it");
        let blocks = records[1]["message"]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 3, "{text}");
        assert_eq!(blocks[1]["name"], "Write");
        assert_eq!(
            blocks[1]["input"]["file_path"],
            cwd.join("notes.txt").display().to_string()
        );
        assert_eq!(blocks[2]["name"], "Read");
        assert_eq!(records[2]["message"]["content"][0]["type"], "tool_result");
        assert_eq!(records[2]["message"]["content"][0]["tool_use_id"], "t1");
        assert_eq!(records[3]["message"]["content"][0]["name"], "Bash");
        assert_eq!(records[1]["parentUuid"], records[0]["uuid"]);
    }

    /// A longer log only appends: the bytes already written stay, so a
    /// reader never sees the file shrink.
    #[test]
    fn a_growing_log_appends_to_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let first = [item("user", json!({"text": "one"}))];
        log(dir.path(), &first);
        let path = write(dir.path(), "s", dir.path()).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();

        log(
            dir.path(),
            &[first[0].clone(), item("user", json!({"text": "two"}))],
        );
        write(dir.path(), "s", dir.path()).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.starts_with(&before), "{after}");
        assert_eq!(after.lines().count(), 2);

        // A log that no longer extends the file is written whole.
        log(dir.path(), &[item("user", json!({"text": "other"}))]);
        write(dir.path(), "s", dir.path()).unwrap();
        let rewritten = std::fs::read_to_string(&path).unwrap();
        assert_eq!(rewritten.lines().count(), 1);
        assert!(rewritten.contains("other"));
    }

    /// An empty log still gives a hook a file to open.
    #[test]
    fn a_log_with_no_records_still_writes_a_file() {
        let dir = tempfile::tempdir().unwrap();
        log(dir.path(), &[json!({"v": 1, "id": "s"})]);
        let path = write(dir.path(), "s", dir.path()).unwrap();
        assert!(path.is_file());
    }
}

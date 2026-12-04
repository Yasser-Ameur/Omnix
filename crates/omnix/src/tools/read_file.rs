//! `read_file {path, offset?, limit?}`: level 0, parallel safe. `offset` and
//! `limit` are line counts, not bytes, since a model asking for "the next 50
//! lines" of a file it has already seen the head of is the common case.

use serde_json::{Value, json};

use crate::model::ToolOutcome;

use super::{reader_root, resolve};

pub fn call(root: &std::path::Path, args: &Value) -> ToolOutcome {
    let Some(path) = args.get("path").and_then(Value::as_str) else {
        return ToolOutcome::Denied("`read_file` needs a `path`".into());
    };
    // A path under the call's spill folder reads there (`reader_root`).
    let (spill_root, rel) = reader_root(root, path);
    let resolved = match resolve(&spill_root, &rel) {
        Ok(p) => p,
        Err(reason) => return ToolOutcome::Denied(reason),
    };
    let content = match std::fs::read_to_string(&resolved) {
        Ok(c) => c,
        Err(e) => return ToolOutcome::Denied(format!("cannot read `{path}`: {e}")),
    };

    let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize);

    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len();
    let slice: Vec<&str> = lines
        .into_iter()
        .skip(offset)
        .take(limit.unwrap_or(usize::MAX))
        .collect();

    ToolOutcome::Ok(json!({
        "path": path,
        "content": slice.join("\n"),
        "total_lines": total,
        "offset": offset,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_whole_file_by_default() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree").unwrap();
        let out = call(dir.path(), &json!({"path": "a.txt"}));
        match out {
            ToolOutcome::Ok(v) => {
                assert_eq!(v["content"], "one\ntwo\nthree");
                assert_eq!(v["total_lines"], 3);
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn respects_offset_and_limit() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\nfour").unwrap();
        let out = call(
            dir.path(),
            &json!({"path": "a.txt", "offset": 1, "limit": 2}),
        );
        match out {
            ToolOutcome::Ok(v) => assert_eq!(v["content"], "two\nthree"),
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn a_path_escaping_the_root_is_denied() {
        let dir = tempfile::tempdir().unwrap();
        let out = call(dir.path(), &json!({"path": "../outside.txt"}));
        assert!(matches!(out, ToolOutcome::Denied(_)));
    }
}

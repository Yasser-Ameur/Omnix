//! `list_dir {path?, depth?, response_format?}`: level 0, parallel safe.
//! Hidden entries (dotfiles) are always excluded; depth is capped at 3
//! regardless of what the model asked for, since a deeper walk belongs to
//! `grep_files` or a second call, not one unbounded tree.

use std::path::Path;

use serde_json::{Value, json};

use crate::model::ToolOutcome;

use super::{reader_root, resolve};

const MAX_DEPTH: u64 = 3;

pub fn call(root: &Path, args: &Value) -> ToolOutcome {
    let rel = args.get("path").and_then(Value::as_str).unwrap_or(".");
    // A path under the call's spill folder reads there, that folder its
    // root, so its entries are named from it (`reader_root`).
    let (root_buf, rel) = reader_root(root, rel);
    let (root, rel) = (root_buf.as_path(), rel.as_str());
    let start = match resolve(root, rel) {
        Ok(p) => p,
        Err(reason) => return ToolOutcome::Denied(reason),
    };
    if !start.is_dir() {
        return ToolOutcome::Denied(format!("`{rel}` is not a directory"));
    }
    let depth = args
        .get("depth")
        .and_then(Value::as_u64)
        .unwrap_or(MAX_DEPTH)
        .min(MAX_DEPTH);
    let detailed = args.get("response_format").and_then(Value::as_str) == Some("detailed");

    let Ok(root_canon) = root.canonicalize() else {
        return ToolOutcome::Denied("cannot resolve root".into());
    };
    let mut entries = Vec::new();
    walk(&start, &root_canon, 0, depth, &mut entries);
    entries.sort();

    if detailed {
        let items: Vec<Value> = entries
            .iter()
            .map(|rel_path| {
                let is_dir = root.join(rel_path).is_dir();
                json!({"path": rel_path, "type": if is_dir { "dir" } else { "file" }})
            })
            .collect();
        ToolOutcome::Ok(json!({"entries": items}))
    } else {
        ToolOutcome::Ok(json!({"entries": entries}))
    }
}

fn walk(dir: &Path, root: &Path, depth: u64, max_depth: u64, out: &mut Vec<String>) {
    if depth >= max_depth {
        return;
    }
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in read.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        out.push(rel);
        if path.is_dir() {
            walk(&path, root, depth + 1, max_depth, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_entries_and_excludes_hidden_ones() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "").unwrap();
        std::fs::write(dir.path().join(".hidden"), "").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub").join("b.txt"), "").unwrap();
        let out = call(dir.path(), &json!({}));
        match out {
            ToolOutcome::Ok(v) => {
                let entries: Vec<String> = v["entries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|e| e.as_str().unwrap().to_string())
                    .collect();
                assert!(entries.contains(&"a.txt".to_string()));
                assert!(entries.contains(&"sub".to_string()));
                assert!(entries.contains(&"sub/b.txt".to_string()));
                assert!(!entries.iter().any(|e| e.contains(".hidden")));
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn depth_is_capped_at_three_even_if_asked_for_more() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = dir.path().to_path_buf();
        for i in 0..6 {
            p = p.join(format!("d{i}"));
            std::fs::create_dir(&p).unwrap();
        }
        let out = call(dir.path(), &json!({"depth": 100}));
        match out {
            ToolOutcome::Ok(v) => {
                let entries: Vec<String> = v["entries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|e| e.as_str().unwrap().to_string())
                    .collect();
                assert!(!entries.iter().any(|e| e.contains("d3/d4")));
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn a_path_escaping_the_root_is_denied() {
        let dir = tempfile::tempdir().unwrap();
        let out = call(dir.path(), &json!({"path": "../"}));
        assert!(matches!(out, ToolOutcome::Denied(_)));
    }
}

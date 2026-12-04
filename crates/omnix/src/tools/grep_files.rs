//! `grep_files {pattern, path?, regex, max_lines?, response_format?}`: level
//! 0, parallel safe. `regex` picks the match kind; `regex` the crate is
//! already in `Cargo.lock` transitively (`Cargo.toml`'s comment on the
//! dependency), so a `regex: true` search runs a real pattern instead of a
//! hand rolled glob. `regex: false` is a fixed substring search, cheaper and
//! exact for the common "find this identifier" case.

use std::path::Path;

use regex::Regex;
use serde_json::{Value, json};

use crate::model::ToolOutcome;

use super::{reader_root, resolve};

const MAX_LINES: usize = 200;

pub fn call(root: &Path, args: &Value) -> ToolOutcome {
    let Some(pattern) = args.get("pattern").and_then(Value::as_str) else {
        return ToolOutcome::Denied("`grep_files` needs a `pattern`".into());
    };
    let rel = args.get("path").and_then(Value::as_str).unwrap_or(".");
    // A path under the call's spill folder reads there, that folder its
    // root, so its entries are named from it (`reader_root`).
    let (root_buf, rel) = reader_root(root, rel);
    let (root, rel) = (root_buf.as_path(), rel.as_str());
    let start = match resolve(root, rel) {
        Ok(p) => p,
        Err(reason) => return ToolOutcome::Denied(reason),
    };
    let use_regex = args.get("regex").and_then(Value::as_bool).unwrap_or(false);
    let max_lines = args
        .get("max_lines")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(MAX_LINES)
        .min(MAX_LINES);
    let detailed = args.get("response_format").and_then(Value::as_str) == Some("detailed");

    let re = if use_regex {
        match Regex::new(pattern) {
            Ok(r) => Some(r),
            Err(e) => return ToolOutcome::Denied(format!("invalid regex `{pattern}`: {e}")),
        }
    } else {
        None
    };

    let root_canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut hits = Vec::new();
    let mut files = Vec::new();
    if start.is_dir() {
        collect_files(&start, &mut files);
    } else {
        files.push(start);
    }
    files.sort();

    'files: for file in files {
        let Ok(content) = std::fs::read_to_string(&file) else {
            continue; // binary or unreadable: skipped, not an error
        };
        // `resolve` hands back the canonical path (`\\?\` on Windows), so a
        // match is named from the canonical root as well.
        let display = file
            .strip_prefix(&root_canon)
            .or_else(|_| file.strip_prefix(root))
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        for (n, line) in content.lines().enumerate() {
            let matched = match &re {
                Some(r) => r.is_match(line),
                None => line.contains(pattern),
            };
            if matched {
                if detailed {
                    hits.push(json!({"file": display, "line": n + 1, "text": line}));
                } else {
                    hits.push(json!(format!("{display}:{}:{line}", n + 1)));
                }
                if hits.len() >= max_lines {
                    break 'files;
                }
            }
        }
    }

    ToolOutcome::Ok(json!({"matches": hits}))
}

fn collect_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in read.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, out);
        } else {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fixed_string_search_finds_the_matching_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\nworld\nhello again").unwrap();
        let out = call(dir.path(), &json!({"pattern": "hello"}));
        match out {
            ToolOutcome::Ok(v) => {
                let matches = v["matches"].as_array().unwrap();
                assert_eq!(matches.len(), 2);
                // Named from the root, never by its canonical `\\?\` path.
                assert_eq!(matches[0], "a.txt:1:hello");
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn a_regex_search_matches_a_pattern() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "foo123\nbar\nfoo456").unwrap();
        let out = call(dir.path(), &json!({"pattern": "foo\\d+", "regex": true}));
        match out {
            ToolOutcome::Ok(v) => assert_eq!(v["matches"].as_array().unwrap().len(), 2),
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn a_path_escaping_the_root_is_denied() {
        let dir = tempfile::tempdir().unwrap();
        let out = call(dir.path(), &json!({"pattern": "x", "path": "../"}));
        assert!(matches!(out, ToolOutcome::Denied(_)));
    }
}

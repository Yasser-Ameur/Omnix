//! The desktop's words, ported to the terminal (`docs/omnix.md` 4.11 and 4.12):
//! what a reader, a search, a listing and an edit are called, what their
//! results count, and Codex's verbs for a changed file (`Added`, `Deleted`,
//! `Edited`, `old → new`). The rules are
//! `apps/omnix-desktop/ui/js/transcript.js`'s (`toolCategory`,
//! `explorationCount`, `updateReadRunLine`, `failedVerb`) and `diff.js`'s
//! (`parseApplyPatchSections`, `patchFileRows`, `codexChangeRows`,
//! `changeTitle`, `relativePath`), rewritten here as plain functions over the
//! log's own JSON so the transcript stays free of any rendering.

use serde_json::Value;

/// What a call does, as the desktop sorts it (`toolCategory`): the MCP
/// bridge's `mcp__omnix__` names read as the bare tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Read,
    Search,
    List,
    Write,
    Other,
}

/// `name` without the bridge's `mcp__omnix__` prefix.
pub fn bare(name: &str) -> &str {
    name.strip_prefix("mcp__omnix__").unwrap_or(name)
}

pub fn kind(name: &str) -> Kind {
    match bare(name) {
        "read_file" | "Read" => Kind::Read,
        "grep_files" | "Grep" | "Glob" => Kind::Search,
        "list_dir" | "LS" => Kind::List,
        "apply_patch" | "Edit" | "Write" | "file_change" => Kind::Write,
        _ => Kind::Other,
    }
}

/// A path as the session's folder names it: `cwd`'s prefix dropped
/// (either separator, any case, as the desktop's `relativePath`), a path
/// outside it kept whole, `.` for the folder itself.
pub fn rel_path(cwd: Option<&str>, path: &str) -> String {
    let Some(cwd) = cwd else {
        return path.to_string();
    };
    let norm = |p: &str| p.replace('\\', "/").trim_end_matches('/').to_string();
    let base = norm(cwd).to_lowercase();
    let target = norm(path);
    if base.is_empty() {
        return path.to_string();
    }
    if target.to_lowercase() == base {
        return ".".to_string();
    }
    let lower = target.to_lowercase();
    match lower.strip_prefix(&format!("{base}/")) {
        Some(rest) => target[target.len() - rest.len()..].to_string(),
        None => path.to_string(),
    }
}

/// The last component of `path`, either separator.
pub fn base_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn field<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| input.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
}

/// The file a read, a listing or a single file write names.
pub fn target_path(input: &Value) -> Option<&str> {
    field(input, &["path", "file_path", "notebook_path"])
}

/// A reader's or a write's heading, the desktop's card header in the
/// terminal's `Name(args)` form: `Read(src/a.rs)`, `List(src)`,
/// `Search(fn main)` (`in <folder>` only when it is not the session's
/// folder), `Edit(src/a.rs)` and `Write(notes.txt)` for a
/// patch that only adds files, as hooks see it. `None` for any other tool,
/// which keeps its own heading.
pub fn heading(name: &str, input: &Value, cwd: Option<&str>) -> Option<String> {
    let rel = |p: &str| rel_path(cwd, p);
    Some(match (kind(name), bare(name)) {
        (Kind::Read, _) => format!("Read({})", target_path(input).map(rel).unwrap_or_default()),
        (Kind::List, _) => format!(
            "List({})",
            target_path(input).map(rel).unwrap_or_else(|| ".".into())
        ),
        (Kind::Search, _) => {
            let pattern = field(input, &["pattern", "query", "regex"]).unwrap_or_default();
            match target_path(input).map(rel) {
                Some(folder) if folder != "." => format!("Search({pattern} in {folder})"),
                _ => format!("Search({pattern})"),
            }
        }
        (Kind::Write, "apply_patch") => {
            let rows = patch_rows(input["patch"].as_str().unwrap_or_default(), cwd);
            let verb = if !rows.is_empty() && rows.iter().all(|r| r.kind == Change::Add) {
                "Write"
            } else {
                "Edit"
            };
            match rows.as_slice() {
                [one] => format!("{verb}({})", one.shown()),
                rows => format!("{verb}({} files)", rows.len()),
            }
        }
        (Kind::Write, "file_change") => {
            let rows = codex_rows(&input["changes"], cwd);
            match rows.as_slice() {
                [one] => format!("Edit({})", one.shown()),
                rows => format!("Edit({} files)", rows.len()),
            }
        }
        (Kind::Write, tool) => format!(
            "{tool}({})",
            target_path(input).map(rel).unwrap_or_default()
        ),
        (Kind::Other, _) => return None,
    })
}

/// The `Warning: truncated output (original size: N bytes, M lines
/// dropped)` banner the output cap writes, as `(original bytes, lines
/// dropped)`.
fn banner(line: &str) -> Option<(u64, u64)> {
    let rest = line.strip_prefix("Warning: truncated output (original size: ")?;
    let (bytes, rest) = rest.split_once(" bytes, ")?;
    let (lines, _) = rest.split_once(" lines dropped)")?;
    Some((bytes.parse().ok()?, lines.parse().ok()?))
}

fn count_lines(text: &str) -> usize {
    let trimmed = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text);
    if trimmed.is_empty() {
        0
    } else {
        trimmed.lines().count()
    }
}

/// The file lines a read covered (`readCovered`): from its offset to the
/// end of the file, or to its whole number limit.
fn read_covered(content: &Value, input: &Value) -> u64 {
    let total = content["total_lines"].as_u64().unwrap_or(0);
    let whole = total.saturating_sub(content["offset"].as_u64().unwrap_or(0));
    match input["limit"].as_u64() {
        Some(limit) => whole.min(limit),
        None => whole,
    }
}

/// Whether the output cap cut this read's `content` in place
/// (`cutInPlace`): a banner line whose counts add up to the read, its kept
/// lines plus those dropped making the lines it covered, and its original
/// size larger than the text kept, so a file that merely holds a banner
/// line counts its own lines.
fn cut_in_place(content: &Value, input: &Value) -> bool {
    let (Some(text), Some(_)) = (content["content"].as_str(), content["total_lines"].as_u64())
    else {
        return false;
    };
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let Some((bytes, dropped)) = lines.iter().find_map(|l| banner(l)) else {
        return false;
    };
    let sum = (lines.len() as u64 - 1) + dropped;
    sum.abs_diff(read_covered(content, input)) <= 1 && bytes > text.len() as u64
}

/// A reader's result as an object: the object itself, or the JSON text a
/// server wrote it as, read back.
pub fn object_of(content: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(content).ok()?;
    value.is_object().then_some(value)
}

/// A read, search or listing's result in Claude Code's words
/// (`explorationCount`): `Read 42 lines`, `Found 3 files`, `Found 5 lines`,
/// `Listed 4 paths`. `None` when there is nothing to count: a reader's
/// object the cap cut whole (a listing's or search's lost items nobody
/// counted), or a kind that is no reader.
pub fn reader_count(name: &str, content: &str, input: &Value) -> Option<String> {
    let kind = kind(name);
    let tool = bare(name);
    let (n, noun) = match object_of(content) {
        Some(obj) if obj.get("content").is_some_and(Value::is_string) => {
            let n = if cut_in_place(&obj, input) {
                read_covered(&obj, input) as usize
            } else {
                count_lines(obj["content"].as_str().unwrap_or_default())
            };
            (n, "line")
        }
        Some(obj) if obj["entries"].is_array() => (obj["entries"].as_array()?.len(), "path"),
        Some(obj) if obj["matches"].is_array() => (obj["matches"].as_array()?.len(), "line"),
        Some(_) => return None,
        None if content.starts_with("{\"") => return capped_read_count(content, input, kind),
        None => {
            let file_list = tool == "Glob" || (tool == "Grep" && input["output_mode"] != "content");
            let trimmed = content.trim();
            if matches!(tool, "Grep" | "Glob") {
                if trimmed.starts_with("No files found") || trimmed.starts_with("No matches found")
                {
                    return Some(format!(
                        "Found 0 {}",
                        if file_list { "files" } else { "lines" }
                    ));
                }
                if let Some(rest) = trimmed.strip_prefix("Found ")
                    && let Some((n, _)) = rest.split_once(' ')
                    && let Ok(n) = n.parse::<usize>()
                    && file_list
                {
                    return Some(phrase(kind, n, "file"));
                }
            }
            (
                count_lines(content),
                if file_list {
                    "file"
                } else if kind == Kind::List {
                    "path"
                } else {
                    "line"
                },
            )
        }
    };
    Some(phrase(kind, n, noun))
}

/// A reader's object the cap cut whole, logged as its cut JSON text: a
/// read still counts the lines it covered from the `total_lines` and
/// `offset` its tail keeps; a listing or search lost items nobody counted.
fn capped_read_count(content: &str, input: &Value, kind: Kind) -> Option<String> {
    let mut lines = content.split('\n');
    let (head, cut, tail) = (lines.next()?, lines.next()?, lines.next()?);
    if lines.next().is_some() || banner(cut).is_none() || !head.starts_with("{\"content\":") {
        return None;
    }
    let number = |key: &str| -> Option<u64> {
        let at = tail.rfind(&format!("\"{key}\":"))? + key.len() + 3;
        let digits: String = tail[at..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse().ok()
    };
    let obj = serde_json::json!({"total_lines": number("total_lines")?, "offset": number("offset").unwrap_or(0)});
    Some(phrase(kind, read_covered(&obj, input) as usize, "line"))
}

fn phrase(kind: Kind, n: usize, noun: &str) -> String {
    let verb = match kind {
        Kind::Read => "Read",
        Kind::List => "Listed",
        _ => "Found",
    };
    let plural = if n == 1 { "" } else { "s" };
    format!("{verb} {n} {noun}{plural}")
}

/// What one file of a write did (`diff.js`'s row `kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Add,
    Delete,
    Update,
}

/// One file of a write, `diff.js`'s files changed row: its path as shown
/// (`old → new` for a move), its bare diff lines and its counts, `None`
/// where nobody counted them.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub path: String,
    pub moved_to: Option<String>,
    pub kind: Change,
    pub diff: Vec<String>,
    pub counts: Option<(usize, usize)>,
}

impl Row {
    /// The path the row shows: `old → new` for a move.
    pub fn shown(&self) -> String {
        match &self.moved_to {
            Some(to) => format!("{} \u{2192} {to}", self.path),
            None => self.path.clone(),
        }
    }

    /// `Added notes.txt +3 -0`, `Deleted stale.txt` (no counts),
    /// `Edited a.rs → b.rs +1 -1`: Codex's verb, the path, then the counts
    /// where known (`changeTitle` and `fileTitle`).
    pub fn title(&self) -> String {
        let verb = match self.kind {
            Change::Add => "Added",
            Change::Delete => "Deleted",
            Change::Update => "Edited",
        };
        let mut out = format!("{verb} {}", self.shown());
        if let Some((added, removed)) = self.counts {
            out.push_str(&format!(" +{added} -{removed}"));
        }
        out
    }
}

/// An `apply_patch` patch's files (`parseApplyPatchSections` and
/// `patchFileRows`): an Add counts every body line, an Update its `+` and
/// `-` lines with `@@` dropped, a `*** Move to:` line makes it a move, and
/// a Delete counts nothing until a result reports the lines it held.
pub fn patch_rows(patch: &str, cwd: Option<&str>) -> Vec<Row> {
    let lines: Vec<&str> = patch.split('\n').collect();
    let mut rows = Vec::new();
    let mut i = 0;
    while i < lines.len() && lines[i].trim() != "*** Begin Patch" {
        i += 1;
    }
    i += 1;
    while i < lines.len() && lines[i].trim() != "*** End Patch" {
        let line = lines[i].trim_end_matches('\r');
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            i += 1;
            let mut body = Vec::new();
            while i < lines.len() && !lines[i].starts_with("*** ") {
                let l = lines[i].trim_end_matches('\r');
                body.push(if l.starts_with('+') {
                    l.to_string()
                } else {
                    format!("+{l}")
                });
                i += 1;
            }
            if body.last().map(String::as_str) == Some("+") {
                body.pop();
            }
            let n = body.len();
            rows.push(Row {
                path: rel_path(cwd, path.trim()),
                moved_to: None,
                kind: Change::Add,
                diff: body,
                counts: Some((n, 0)),
            });
        } else if let Some(path) = line.strip_prefix("*** Update File: ") {
            i += 1;
            let mut moved_to = None;
            if let Some(to) = lines
                .get(i)
                .and_then(|l| l.trim_end_matches('\r').strip_prefix("*** Move to: "))
            {
                moved_to = Some(rel_path(cwd, to.trim()));
                i += 1;
            }
            let mut body = Vec::new();
            let (mut added, mut removed) = (0, 0);
            while i < lines.len() && !lines[i].starts_with("*** ") {
                let l = lines[i].trim_end_matches('\r');
                if !l.starts_with("@@") {
                    if l.starts_with('+') {
                        added += 1;
                    } else if l.starts_with('-') {
                        removed += 1;
                    }
                    body.push(l.to_string());
                }
                i += 1;
            }
            rows.push(Row {
                path: rel_path(cwd, path.trim()),
                moved_to,
                kind: Change::Update,
                diff: body,
                counts: Some((added, removed)),
            });
        } else if let Some(path) = line.strip_prefix("*** Delete File: ") {
            i += 1;
            rows.push(Row {
                path: rel_path(cwd, path.trim()),
                moved_to: None,
                kind: Change::Delete,
                diff: Vec::new(),
                counts: None,
            });
        } else {
            i += 1;
        }
    }
    rows
}

/// A Codex `file_change` item's `changes` (`codexChangeRows`): `kind` a
/// word or `{type, move_path}`; with no `diff` nothing is counted.
pub fn codex_rows(changes: &Value, cwd: Option<&str>) -> Vec<Row> {
    changes
        .as_array()
        .into_iter()
        .flatten()
        .map(|change| {
            let word = change["kind"]
                .as_str()
                .or_else(|| change["kind"]["type"].as_str())
                .unwrap_or("update");
            let kind = match word {
                "add" => Change::Add,
                "delete" => Change::Delete,
                _ => Change::Update,
            };
            let path = rel_path(cwd, change["path"].as_str().unwrap_or("?"));
            let moved_to = change["kind"]["move_path"]
                .as_str()
                .map(|to| rel_path(cwd, to));
            let (diff, counts) = match change["diff"].as_str() {
                None => (Vec::new(), None),
                Some(text) => {
                    let lines: Vec<&str> = text.trim_end_matches('\n').split('\n').collect();
                    let body: Vec<String> = match kind {
                        Change::Add => lines.iter().map(|l| format!("+{l}")).collect(),
                        Change::Delete => lines.iter().map(|l| format!("-{l}")).collect(),
                        Change::Update => lines
                            .iter()
                            .filter(|l| {
                                !l.starts_with("@@")
                                    && !l.starts_with("--- ")
                                    && !l.starts_with("+++ ")
                            })
                            .map(|l| l.to_string())
                            .collect(),
                    };
                    let added = body.iter().filter(|l| l.starts_with('+')).count();
                    let removed = body.iter().filter(|l| l.starts_with('-')).count();
                    (body, Some((added, removed)))
                }
            };
            Row {
                path,
                moved_to,
                kind,
                diff,
                counts,
            }
        })
        .collect()
}

/// A line diff of `old` against `new` as `+`/`-`/` ` lines, the longest
/// common subsequence kept, as `diff.js`'s `diffLines`. Past a million
/// cell table it gives up on matching and reads every old line removed and
/// every new one added, so a huge edit never stalls a redraw.
pub fn line_diff(old: &str, new: &str) -> Vec<String> {
    let a: Vec<&str> = if old.is_empty() {
        Vec::new()
    } else {
        old.trim_end_matches('\n').split('\n').collect()
    };
    let b: Vec<&str> = if new.is_empty() {
        Vec::new()
    } else {
        new.trim_end_matches('\n').split('\n').collect()
    };
    if a.len().saturating_mul(b.len()) > 1_000_000 {
        return a
            .iter()
            .map(|l| format!("-{l}"))
            .chain(b.iter().map(|l| format!("+{l}")))
            .collect();
    }
    let mut table = vec![vec![0u32; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            table[i][j] = if a[i] == b[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            out.push(format!(" {}", a[i]));
            i += 1;
            j += 1;
        } else if i < a.len() && (j == b.len() || table[i + 1][j] >= table[i][j + 1]) {
            out.push(format!("-{}", a[i]));
            i += 1;
        } else {
            out.push(format!("+{}", b[j]));
            j += 1;
        }
    }
    out
}

/// The files a successful write changed, as its result settles them: an
/// `apply_patch`'s rows with each Delete counted from its result's
/// `deleted` (`+0 -N`) and each Add its result lists in `replaced` read as
/// an uncounted edit; a delegated `Edit` diffed client side; a delegated
/// `Write` added when its result says `File created successfully`, else an
/// edit of a file whose earlier lines nobody counted; a Codex change as it
/// came.
pub fn write_rows(name: &str, input: &Value, content: &str, cwd: Option<&str>) -> Vec<Row> {
    match bare(name) {
        "apply_patch" => {
            let result = object_of(content).unwrap_or_default();
            let listed = |key: &str, path: &str| -> Option<Value> {
                result[key].as_array()?.iter().find_map(|entry| {
                    let p = entry.as_str().or_else(|| entry["path"].as_str())?;
                    (rel_path(cwd, p) == path).then(|| entry.clone())
                })
            };
            patch_rows(input["patch"].as_str().unwrap_or_default(), cwd)
                .into_iter()
                .map(|mut row| {
                    match row.kind {
                        Change::Delete => {
                            row.counts = listed("deleted", &row.path)
                                .and_then(|e| e["lines"].as_u64())
                                .map(|n| (0, n as usize));
                        }
                        Change::Add if listed("replaced", &row.path).is_some() => {
                            row.kind = Change::Update;
                            row.counts = None;
                        }
                        _ => {}
                    }
                    row
                })
                .collect()
        }
        "file_change" => codex_rows(&input["changes"], cwd),
        tool @ ("Edit" | "Write") => {
            let path = rel_path(cwd, target_path(input).unwrap_or("?"));
            let created = tool == "Write" && content.contains("File created successfully");
            let diff = if tool == "Write" {
                line_diff("", input["content"].as_str().unwrap_or_default())
            } else {
                line_diff(
                    input["old_string"].as_str().unwrap_or_default(),
                    input["new_string"].as_str().unwrap_or_default(),
                )
            };
            let count = |sign: char| diff.iter().filter(|l| l.starts_with(sign)).count();
            let counts = (tool == "Edit" || created).then(|| (count('+'), count('-')));
            vec![Row {
                path,
                moved_to: None,
                kind: if created { Change::Add } else { Change::Update },
                diff,
                counts,
            }]
        }
        _ => Vec::new(),
    }
}

/// A write's result line: one file's title (`Added notes.txt +3 -0`), or
/// `Edited N files` with the counted rows summed once, as Codex words any
/// change of several files.
pub fn write_summary(rows: &[Row]) -> String {
    match rows {
        [one] => one.title(),
        rows => {
            let counted: Vec<(usize, usize)> = rows.iter().filter_map(|r| r.counts).collect();
            let mut out = format!("Edited {} files", rows.len());
            if !counted.is_empty() {
                let added: usize = counted.iter().map(|c| c.0).sum();
                let removed: usize = counted.iter().map(|c| c.1).sum();
                out.push_str(&format!(" +{added} -{removed}"));
            }
            out
        }
    }
}

/// A failed write, verb first as Codex's `Failed to apply patch`: one file
/// named with its section's verb (`Failed to add notes.txt`, `Failed to
/// delete stale.txt`, `Failed to write notes.txt` for a delegated Write,
/// `Failed to edit notes.txt`), several files `Failed to apply patch`.
pub fn failed_write(name: &str, input: &Value, cwd: Option<&str>) -> String {
    let tool = bare(name);
    let rows = match tool {
        "apply_patch" => patch_rows(input["patch"].as_str().unwrap_or_default(), cwd),
        "file_change" => codex_rows(&input["changes"], cwd),
        _ => {
            return format!(
                "Failed to {} {}",
                if tool == "Write" { "write" } else { "edit" },
                rel_path(cwd, target_path(input).unwrap_or("?"))
            );
        }
    };
    match rows.as_slice() {
        [row] => {
            let verb = match row.kind {
                Change::Add => "add",
                Change::Delete => "delete",
                Change::Update => "edit",
            };
            format!("Failed to {verb} {}", row.shown())
        }
        _ => "Failed to apply patch".to_string(),
    }
}

/// A run of merged reads' line (`updateReadRunLine`): `Read 3 files` with
/// the files' names after it, or `Read src/a.rs` when every call read the
/// one file.
/// A read that named no file is keyed `call:<id>` (the desktop's
/// `updateReadRunLine`): it counts as a file and names none.
pub fn read_run_line(paths: &[String]) -> String {
    let mut unique: Vec<&String> = Vec::new();
    for p in paths {
        if !unique.contains(&p) {
            unique.push(p);
        }
    }
    let mut names: Vec<&str> = Vec::new();
    for p in &unique {
        if p.starts_with("call:") {
            continue;
        }
        let name = base_name(p);
        if !names.contains(&name) {
            names.push(name);
        }
    }
    if unique.len() == 1 && names.len() == 1 {
        return format!("Read {}", unique[0]);
    }
    if unique.len() == 1 {
        return "Read 1 file".to_string();
    }
    format!("Read {} files  {}", unique.len(), names.join(", "))
        .trim_end()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn readers_head_in_the_desktops_words_with_paths_from_the_session_folder() {
        let cwd = Some("C:\\w\\app");
        assert_eq!(
            heading("read_file", &json!({"path": "src/a.rs"}), cwd).unwrap(),
            "Read(src/a.rs)"
        );
        assert_eq!(
            heading("Read", &json!({"file_path": "C:/w/app/src/b.rs"}), cwd).unwrap(),
            "Read(src/b.rs)"
        );
        assert_eq!(heading("list_dir", &json!({}), cwd).unwrap(), "List(.)");
        assert_eq!(
            heading(
                "mcp__omnix__grep_files",
                &json!({"pattern": "fn main"}),
                cwd
            )
            .unwrap(),
            "Search(fn main)"
        );
        assert_eq!(
            heading(
                "Grep",
                &json!({"pattern": "todo", "path": "C:\\w\\app\\docs"}),
                cwd
            )
            .unwrap(),
            "Search(todo in docs)"
        );
        assert_eq!(heading("run_command", &json!({"command": "ls"}), cwd), None);
    }

    #[test]
    fn a_patch_heads_edit_or_write_and_names_one_file_or_counts_several() {
        let add = "*** Begin Patch\n*** Add File: notes.txt\n+one\n+two\n*** End Patch";
        let two = "*** Begin Patch\n*** Update File: a.rs\n@@\n-x\n+y\n*** Delete File: b.rs\n*** End Patch";
        assert_eq!(
            heading("apply_patch", &json!({"patch": add}), None).unwrap(),
            "Write(notes.txt)"
        );
        assert_eq!(
            heading("apply_patch", &json!({"patch": two}), None).unwrap(),
            "Edit(2 files)"
        );
    }

    #[test]
    fn reader_results_count_in_claude_codes_words() {
        let read = json!({"content": "a\nb\nc\n", "total_lines": 3}).to_string();
        assert_eq!(
            reader_count("read_file", &read, &json!({})).unwrap(),
            "Read 3 lines"
        );
        let one = json!({"content": "only", "total_lines": 1}).to_string();
        assert_eq!(
            reader_count("read_file", &one, &json!({})).unwrap(),
            "Read 1 line"
        );
        let list = json!({"entries": ["a", "b"]}).to_string();
        assert_eq!(
            reader_count("list_dir", &list, &json!({})).unwrap(),
            "Listed 2 paths"
        );
        let grep = json!({"matches": ["a.rs:1:x"]}).to_string();
        assert_eq!(
            reader_count("grep_files", &grep, &json!({})).unwrap(),
            "Found 1 line"
        );
        assert_eq!(
            reader_count("Glob", "Found 4 files\na\nb\nc\nd", &json!({})).unwrap(),
            "Found 4 files"
        );
        assert_eq!(
            reader_count(
                "Grep",
                "No matches found",
                &json!({"output_mode": "content"})
            )
            .unwrap(),
            "Found 0 lines"
        );
        assert_eq!(
            reader_count("Read", "     1\tfn main() {}\n     2\t}\n", &json!({})).unwrap(),
            "Read 2 lines"
        );
    }

    /// A read the cap cut in place counts the lines it covered, while a
    /// file that merely holds a banner line counts its own lines.
    #[test]
    fn a_capped_read_counts_the_lines_it_covered() {
        let text = "head\nWarning: truncated output (original size: 90000 bytes, 898 lines dropped)\ntail\n";
        let capped = json!({"content": text, "total_lines": 900}).to_string();
        assert_eq!(
            reader_count("read_file", &capped, &json!({})).unwrap(),
            "Read 900 lines"
        );
        let fixture = json!({"content": text, "total_lines": 3}).to_string();
        assert_eq!(
            reader_count("read_file", &fixture, &json!({})).unwrap(),
            "Read 3 lines"
        );
        let whole = "{\"content\":\"a\\nb\nWarning: truncated output (original size: 99999 bytes, 10 lines dropped)\nz\",\"total_lines\":500,\"offset\":100}";
        assert_eq!(
            reader_count("read_file", whole, &json!({})).unwrap(),
            "Read 400 lines"
        );
        let listing = "{\"entries\":[\"a\",\nWarning: truncated output (original size: 99999 bytes, 10 lines dropped)\n\"z\"]}";
        assert_eq!(reader_count("list_dir", listing, &json!({})), None);
    }

    #[test]
    fn a_patchs_files_read_in_codexs_verbs_with_old_to_new_for_a_move() {
        let patch = "*** Begin Patch\n*** Add File: notes.txt\n+one\n+\n*** Update File: src/a.rs\n*** Move to: src/b.rs\n@@ fn\n-old\n+new\n*** Delete File: stale.txt\n*** End Patch";
        let rows = patch_rows(patch, None);
        let titles: Vec<String> = rows.iter().map(Row::title).collect();
        assert_eq!(
            titles,
            [
                "Added notes.txt +1 -0",
                "Edited src/a.rs \u{2192} src/b.rs +1 -1",
                "Deleted stale.txt"
            ]
        );
        let result =
            json!({"applied": [], "deleted": [{"path": "stale.txt", "lines": 12}], "replaced": []})
                .to_string();
        let settled = write_rows("apply_patch", &json!({"patch": patch}), &result, None);
        assert_eq!(settled[2].title(), "Deleted stale.txt +0 -12");
        assert_eq!(write_summary(&settled), "Edited 3 files +2 -13");
        assert_eq!(write_summary(&settled[..1]), "Added notes.txt +1 -0");
    }

    #[test]
    fn an_add_that_replaced_a_file_reads_edited_with_no_counts() {
        let patch = "*** Begin Patch\n*** Add File: README.md\n+hi\n*** End Patch";
        let result =
            json!({"applied": ["README.md"], "deleted": [], "replaced": ["README.md"]}).to_string();
        let rows = write_rows("apply_patch", &json!({"patch": patch}), &result, None);
        assert_eq!(write_summary(&rows), "Edited README.md");
    }

    #[test]
    fn delegated_edits_and_writes_count_client_side_and_a_replacing_write_claims_none() {
        let edit =
            json!({"file_path": "/w/a.rs", "old_string": "a\nb\nc", "new_string": "a\nB\nc\nd"});
        let rows = write_rows("Edit", &edit, "The file was updated", Some("/w"));
        assert_eq!(write_summary(&rows), "Edited a.rs +2 -1");
        let write = json!({"file_path": "/w/new.txt", "content": "x\ny\n"});
        let made = write_rows(
            "Write",
            &write,
            "File created successfully at: /w/new.txt",
            Some("/w"),
        );
        assert_eq!(write_summary(&made), "Added new.txt +2 -0");
        let replaced = write_rows(
            "Write",
            &write,
            "The file /w/new.txt has been updated",
            Some("/w"),
        );
        assert_eq!(write_summary(&replaced), "Edited new.txt");
        let codex = json!({"changes": [{"path": "/w/x.rs", "kind": "add"}]});
        assert_eq!(
            write_summary(&write_rows("file_change", &codex, "", Some("/w"))),
            "Added x.rs"
        );
    }

    #[test]
    fn a_failed_write_names_its_file_verb_first_or_says_failed_to_apply_patch() {
        let add = json!({"patch": "*** Begin Patch\n*** Add File: notes2.txt\n+x\n*** End Patch"});
        assert_eq!(
            failed_write("apply_patch", &add, None),
            "Failed to add notes2.txt"
        );
        let del = json!({"patch": "*** Begin Patch\n*** Delete File: stale.txt\n*** End Patch"});
        assert_eq!(
            failed_write("apply_patch", &del, None),
            "Failed to delete stale.txt"
        );
        let two = json!({"patch": "*** Begin Patch\n*** Delete File: a\n*** Delete File: b\n*** End Patch"});
        assert_eq!(
            failed_write("apply_patch", &two, None),
            "Failed to apply patch"
        );
        assert_eq!(
            failed_write("Write", &json!({"file_path": "notes.txt"}), None),
            "Failed to write notes.txt"
        );
        assert_eq!(
            failed_write("Edit", &json!({"file_path": "notes.txt"}), None),
            "Failed to edit notes.txt"
        );
    }

    #[test]
    fn a_read_run_names_its_files_or_the_one_file_every_call_read() {
        let paths = |ps: &[&str]| ps.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        assert_eq!(
            read_run_line(&paths(&["src/a.rs", "src/b.rs", "docs/a.rs"])),
            "Read 3 files  a.rs, b.rs"
        );
        assert_eq!(
            read_run_line(&paths(&["src/a.rs", "src/a.rs"])),
            "Read src/a.rs"
        );
        // A read that named no file counts and names nothing.
        assert_eq!(
            read_run_line(&paths(&["src/a.rs", "call:c2"])),
            "Read 2 files  a.rs"
        );
        assert_eq!(
            read_run_line(&paths(&["call:c1", "call:c1"])),
            "Read 1 file"
        );
    }

    #[test]
    fn a_line_diff_keeps_the_common_lines() {
        assert_eq!(line_diff("a\nb\nc", "a\nB\nc"), [" a", "-b", "+B", " c"]);
        assert_eq!(line_diff("", "x\n"), ["+x"]);
    }
}

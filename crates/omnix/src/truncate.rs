//! Middle truncation for a tool result that outgrew its cap (`docs/omnix.md`
//! 4.4, 4.5): keep the head and the tail, drop the middle, and say so with
//! Codex's banner, since a model that sees only the head of a long file or
//! command output is worse off than one told plainly what it is missing.
//!
//! The cap itself is a per model `Policy` (`docs/omnix.md` 1b), never one flat number for every model: a large context
//! model can afford more of a tool result than a small one, and a token
//! budget is what a context window is actually measured in. There is no
//! tokenizer dependency in this crate, so `Policy::Tokens` estimates four
//! bytes per token (Codex's own rough conversion, `approx_bytes_for_tokens`)
//! and reduces to the same byte-budget math `Policy::Bytes` already uses.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The tool output cap every writer applies unless a run sets its own
/// `output_cap_bytes`: the loop's `Limits`, the server's own result writers
/// and `replay`, which must truncate the way the log's writer did.
pub const DEFAULT_OUTPUT_CAP: usize = 16 * 1024;

/// How a tool result's byte budget is set. `Bytes` is a flat cap; `Tokens` is estimated at four bytes per token so no
/// tokenizer needs to ship here, and is converted to a byte budget once via
/// [`Policy::byte_budget`] before any truncation math runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Policy {
    Bytes(usize),
    Tokens(usize),
}

impl Policy {
    /// The number of bytes this policy allows, so every caller downstream
    /// (the middle truncation, the item-omission split) works in one unit
    /// regardless of how the cap was expressed.
    pub fn byte_budget(&self) -> usize {
        match self {
            Policy::Bytes(n) => *n,
            Policy::Tokens(n) => n.saturating_mul(4),
        }
    }

    /// Whether this policy is a token budget, so the banner can say so.
    fn is_tokens(&self) -> bool {
        matches!(self, Policy::Tokens(_))
    }
}

/// Truncates a tool result. A JSON array is truncated by whole trailing
/// items (Codex's `[omitted N items]` shape): an item that would need to be
/// cut mid way is instead dropped along with everything after it, so the
/// model never sees a half formed item. An object over the cap has each
/// string field over its fair share of the room (a file's `content`, a
/// command's `stdout` and `stderr`) middle truncated in place, so each text
/// keeps its head and tail inside valid JSON; when the other fields alone
/// fill the cap, the whole object is middle truncated as text. Anything
/// else is stringified and middle truncated as text.
pub fn truncate_value(value: &Value, policy: Policy) -> String {
    match value {
        Value::Array(items) if !items.is_empty() => truncate_items(items, policy),
        Value::Object(map) => truncate_object(map, policy),
        other => truncate_middle(&other.to_string(), policy),
    }
}

fn truncate_object(map: &serde_json::Map<String, Value>, policy: Policy) -> String {
    let whole = Value::Object(map.clone()).to_string();
    let budget = policy.byte_budget();
    if whole.len() <= budget {
        return whole;
    }
    let strings: Vec<(&String, &str)> = map
        .iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k, s)))
        .collect();
    let mut out = map.clone();
    for (key, _) in &strings {
        out.insert((*key).clone(), Value::String(String::new()));
    }
    // The strings' room is the budget less everything else; JSON escaping
    // can overshoot it, so shrink by the overshoot a bounded number of
    // times, then fall back to cutting the whole object as text. A share
    // smaller than the banner never fits (`truncate_middle` keeps the banner
    // alone past such a cap), so an object with too many long strings for
    // each to hold one takes that fallback too.
    let mut room = budget.saturating_sub(Value::Object(out.clone()).to_string().len());
    for _ in 0..8 {
        if room == 0 || strings.is_empty() {
            break;
        }
        let lens: Vec<usize> = strings.iter().map(|(_, s)| s.len()).collect();
        for ((key, text), share) in strings.iter().zip(fair_shares(&lens, room)) {
            let cut = truncate_middle(text, same_kind(policy, share));
            out.insert((*key).clone(), Value::String(cut));
        }
        let s = Value::Object(out.clone()).to_string();
        if s.len() <= budget {
            return s;
        }
        room = room.saturating_sub(s.len() - budget);
    }
    truncate_middle(&whole, policy)
}

/// Splits `room` bytes across strings of `lens`: each gets an equal share,
/// and what a short one leaves unused goes to the longer ones, so a small
/// field stays whole and two large ones (a command's stdout and stderr)
/// each keep a head and a tail.
pub(crate) fn fair_shares(lens: &[usize], room: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..lens.len()).collect();
    order.sort_by_key(|&i| lens[i]);
    let mut shares = vec![0; lens.len()];
    let mut left = room;
    for (done, &i) in order.iter().enumerate() {
        let share = (left / (lens.len() - done)).min(lens[i]);
        shares[i] = share;
        left -= share;
    }
    shares
}

/// `policy` less `bytes`, in its own unit: the room a note after the
/// banner takes (`spill::with_note`).
pub fn shrink(policy: Policy, bytes: usize) -> Policy {
    same_kind(policy, policy.byte_budget().saturating_sub(bytes))
}

/// `bytes` expressed in `policy`'s own unit, so the banner still names it.
fn same_kind(policy: Policy, bytes: usize) -> Policy {
    match policy {
        Policy::Bytes(_) => Policy::Bytes(bytes),
        Policy::Tokens(_) => Policy::Tokens(bytes / 4),
    }
}

/// Drops whole trailing items past `policy`'s budget, replacing them with one
/// `[omitted N items]` marker instead of cutting inside the last item that
/// fits.
fn truncate_items(items: &[Value], policy: Policy) -> String {
    let budget = policy.byte_budget();
    let mut used = 0usize;
    let mut kept_count = 0usize;
    for item in items {
        let cost = item.to_string().len();
        if used + cost > budget {
            break;
        }
        used += cost;
        kept_count += 1;
    }
    if kept_count == items.len() {
        return Value::Array(items.to_vec()).to_string();
    }
    let omitted = items.len() - kept_count;
    let mut kept: Vec<Value> = items[..kept_count].to_vec();
    kept.push(Value::String(format!(
        "{OMITTED_START}{omitted}{OMITTED_END}"
    )));
    Value::Array(kept).to_string()
}

/// Truncates `text` to at most `policy`'s byte budget when it is over the
/// cap, keeping roughly half the budget for the head and half for the tail,
/// split on line boundaries so neither side ends mid line. Text at or under
/// the cap is returned unchanged. A cap smaller than the banner itself
/// (under about 90 bytes) keeps the banner alone and so passes the cap:
/// saying what was cut is worth more than a few bytes of either end.
pub fn truncate_middle(text: &str, policy: Policy) -> String {
    truncate_middle_stating(text, policy, text.len())
}

/// [`truncate_middle`] for a text that is itself a cut of a larger one
/// (a command's capture, `process::Captured`): the banner states
/// `stated` bytes, the original's size, rather than the text's own.
pub fn truncate_middle_stating(text: &str, policy: Policy, stated: usize) -> String {
    let total_bytes = text.len();
    let stated = stated.max(total_bytes);
    let cap_bytes = policy.byte_budget();
    if total_bytes <= cap_bytes {
        return text.to_string();
    }

    let lines: Vec<&str> = text.lines().collect();
    // The banner's length depends on the count it states, and the count on
    // the budget the banner leaves. Sizing it again until it held never
    // settled when the count swung across a digit boundary (99 lines one
    // pass, 100 the next, the banner one byte longer, back to 99...), so
    // the room is set once for the widest count this text can drop, every
    // line, and the banner then states this split's own count, which fits.
    let available = cap_bytes.saturating_sub(banner_text(stated, lines.len(), policy).len() + 2);
    let (mut head_lines, mut hu) = take_head(&lines, available / 2);
    let (tail_lines, tu) = take_tail(&lines, available - hu);
    // Give the head whatever the tail left unused, since a short tail
    // (few, long lines) should not waste head budget.
    if hu + tu < available {
        let (h2, u2) = take_head(&lines, available - tu);
        if u2 > hu {
            (head_lines, hu) = (h2, u2);
        }
    }
    let dropped_lines = lines
        .len()
        .saturating_sub(head_lines.len() + tail_lines.len());
    let banner = banner_text(stated, dropped_lines, policy);
    // A few long lines (a minified bundle, one huge JSON line) leave a side
    // empty or most of the budget unused: cut inside the lines instead, as
    // Codex's middle chars truncation does, so the text is never lost. A
    // split that dropped nothing still has to cut: `lines()` strips the `\r`
    // of a CRLF line, so its costs can fit under the cap while the text does
    // not, and returning it whole would pass the cap.
    if dropped_lines == 0
        || head_lines.is_empty()
        || tail_lines.is_empty()
        || hu + tu < available / 2
    {
        return truncate_chars_stating(text, policy, stated);
    }

    let mut out = String::new();
    out.push_str(&head_lines.join("\n"));
    if !head_lines.is_empty() {
        out.push('\n');
    }
    out.push_str(&banner);
    if !tail_lines.is_empty() {
        out.push('\n');
        out.push_str(&tail_lines.join("\n"));
    }
    out
}

/// The byte cut: half the budget from the head and half from the tail, each
/// on a char boundary, the banner on its own line between them. Its
/// `lines dropped` counts only lines lost whole; the two cut lines are kept
/// in part on either side.
#[cfg(test)]
fn truncate_chars(text: &str, policy: Policy) -> String {
    truncate_chars_stating(text, policy, text.len())
}

fn truncate_chars_stating(text: &str, policy: Policy, stated: usize) -> String {
    let total_bytes = text.len();
    // Sized once for the widest count the cut can state, every newline in
    // the text, as truncate_middle is: a banner sized from one pass's count
    // could grow a digit after the cut was fixed and pass the cap.
    let widest = banner_text(stated, text.matches('\n').count(), policy);
    let available = policy.byte_budget().saturating_sub(widest.len() + 2);
    let head_end = floor_boundary(text, available / 2);
    let tail_start = ceil_boundary(text, total_bytes - (available - head_end));
    // Every newline in the cut ends a line lost whole, except the one
    // ending a head line the cut began inside of. The cut's last piece is
    // empty or a tail line kept in part, so it never counts.
    let head_mid_line = head_end > 0 && !text[..head_end].ends_with('\n');
    let dropped_lines = text[head_end..tail_start]
        .matches('\n')
        .count()
        .saturating_sub(usize::from(head_mid_line));
    let banner = banner_text(stated, dropped_lines, policy);
    let head = &text[..head_end];
    let gap = if head.is_empty() || head.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    format!("{head}{gap}{banner}\n{}", &text[tail_start..])
}

fn floor_boundary(text: &str, mut i: usize) -> usize {
    while !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_boundary(text: &str, mut i: usize) -> usize {
    while !text.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// The words a cut's banner starts with, ends its line count with and ends
/// a token estimate with, and the words around a cut array's marker:
/// `spill::with_note` finds a banner by them.
pub const BANNER_START: &str = "Warning: truncated output (original size: ";
pub const BANNER_LINES_END: &str = "lines dropped)";
pub const BANNER_TOKENS_END: &str = " tokens estimated";
pub const OMITTED_START: &str = "[omitted ";
pub const OMITTED_END: &str = " items]";

/// Our exact banner form (original size in bytes and lines dropped), plus
/// the token estimate when `policy` is a token budget, since that is the
/// unit the cap was actually set in.
fn banner_text(original_bytes: usize, dropped_lines: usize, policy: Policy) -> String {
    let base = format!("{BANNER_START}{original_bytes} bytes, {dropped_lines} {BANNER_LINES_END}");
    if policy.is_tokens() {
        format!("{base}, ~{}{BANNER_TOKENS_END}", original_bytes / 4)
    } else {
        base
    }
}

/// A stream read in pieces that keeps only what a capped result can show
/// (`docs/omnix.md` 4.5): the first `keep` bytes, the
/// last `keep` bytes, and the count of every byte and newline that went
/// by, so a command printing 50 MB holds `2 * keep` bytes, never the 50 MB,
/// and its banner still states the real size.
#[derive(Debug, Clone, Default)]
pub struct HeadTail {
    keep: usize,
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    total: usize,
    newlines: usize,
}

impl HeadTail {
    pub fn new(keep: usize) -> HeadTail {
        HeadTail {
            keep,
            ..HeadTail::default()
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.total += bytes.len();
        self.newlines += bytes.iter().filter(|&&b| b == b'\n').count();
        let take = self.keep.saturating_sub(self.head.len()).min(bytes.len());
        self.head.extend_from_slice(&bytes[..take]);
        let rest = &bytes[take..];
        let rest = &rest[rest.len().saturating_sub(self.keep)..];
        self.tail.extend(rest);
        let over = self.tail.len().saturating_sub(self.keep);
        self.tail.drain(..over);
    }

    /// Every byte pushed, kept or not.
    pub fn total(&self) -> usize {
        self.total
    }

    /// The stream as text in at most `budget` bytes: whole when it fits,
    /// else its head and tail around `truncate_middle`'s banner, which
    /// states the stream's real size and the lines dropped from its middle.
    /// `budget` must not pass `keep`, or bytes dropped on the way would be
    /// missing from the middle without a banner saying so.
    pub fn render(&self, budget: usize) -> String {
        let policy = Policy::Bytes(budget);
        let tail: Vec<u8> = self.tail.iter().copied().collect();
        if self.total == self.head.len() + tail.len() {
            let mut all = self.head.clone();
            all.extend_from_slice(&tail);
            return truncate_middle(&String::from_utf8_lossy(&all), policy);
        }
        let head = String::from_utf8_lossy(&self.head);
        let tail = String::from_utf8_lossy(&tail);
        let widest = banner_text(self.total, self.newlines, policy);
        let available = budget.saturating_sub(widest.len() + 2);
        let mut h = floor_boundary(&head, (available / 2).min(head.len()));
        if let Some(nl) = head[..h].rfind('\n') {
            h = nl + 1;
        }
        let mut t = ceil_boundary(&tail, tail.len().saturating_sub(available - h));
        if let Some(nl) = tail[t..].find('\n')
            && t + nl + 1 < tail.len()
        {
            t += nl + 1;
        }
        let (head, tail) = (&head[..h], &tail[t..]);
        let dropped = self
            .newlines
            .saturating_sub(head.matches('\n').count() + tail.matches('\n').count());
        let banner = banner_text(self.total, dropped, policy);
        let gap = if head.is_empty() || head.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        format!("{head}{gap}{banner}\n{tail}")
    }
}

fn take_head<'a>(lines: &[&'a str], budget: usize) -> (Vec<&'a str>, usize) {
    let mut used = 0;
    let mut out = Vec::new();
    for line in lines {
        let cost = line.len() + 1;
        if used + cost > budget {
            break;
        }
        used += cost;
        out.push(*line);
    }
    (out, used)
}

fn take_tail<'a>(lines: &[&'a str], budget: usize) -> (Vec<&'a str>, usize) {
    let mut used = 0;
    let mut out = Vec::new();
    for line in lines.iter().rev() {
        let cost = line.len() + 1;
        if used + cost > budget {
            break;
        }
        used += cost;
        out.push(*line);
    }
    out.reverse();
    (out, used)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_at_or_under_the_cap_is_returned_unchanged() {
        assert_eq!(truncate_middle("short", Policy::Bytes(100)), "short");
    }

    #[test]
    fn a_one_megabyte_result_reaches_the_model_capped_with_the_banner() {
        let big = "x".repeat(1_000_000);
        let cap = 16 * 1024;
        let out = truncate_middle(&big, Policy::Bytes(cap));
        assert!(out.len() <= cap + 200, "stayed near the cap: {}", out.len());
        assert!(out.contains("Warning: truncated output"));
        assert!(out.contains("original size: 1000000 bytes"));
    }

    #[test]
    fn head_and_tail_content_both_survive_truncation() {
        let mut lines = Vec::new();
        for i in 0..5000 {
            lines.push(format!("line {i}"));
        }
        let text = lines.join("\n");
        let out = truncate_middle(&text, Policy::Bytes(500));
        assert!(out.starts_with("line 0"));
        assert!(out.trim_end().ends_with("line 4999"));
        assert!(out.contains("lines dropped"));
    }

    #[test]
    fn one_line_over_the_cap_keeps_its_head_and_tail_on_char_boundaries() {
        let line = format!("{}{}", "é".repeat(10_000), "z".repeat(10_000));
        let cap = 16 * 1024;
        let out = truncate_middle(&line, Policy::Bytes(cap));
        assert!(out.len() <= cap, "within the cap: {}", out.len());
        assert!(
            out.starts_with("éé") && out.ends_with("zz"),
            "{}",
            &out[..40]
        );
        assert!(out.len() > cap - 200, "most of the budget is text");
        assert!(out.contains("30000 bytes, 0 lines dropped"));
        // Three long lines: the middle one goes whole, the outer two in part.
        let three = ["a", "b", "c"].map(|c| c.repeat(10_000)).join("\n");
        let out = truncate_middle(&three, Policy::Bytes(cap));
        assert!(out.starts_with('a') && out.ends_with('c'));
        assert!(out.contains("1 lines dropped"));
    }

    #[test]
    fn a_byte_cut_counts_every_whole_line_it_drops_wherever_it_lands() {
        // 64 byte lines and every head offset in one line's span, so one
        // shift lands the head cut exactly on a line boundary.
        for shift in 0..64 {
            let body = vec!["y".repeat(63); 200].join("\n");
            let text = format!("{}\n{body}", "s".repeat(shift + 1));
            let out = truncate_chars(&text, Policy::Bytes(4096));
            let at = out.find("Warning: truncated").expect("the banner");
            assert!(
                !out[..at].ends_with("\n\n"),
                "no blank line before the banner"
            );
            let banner_end = at + out[at..].find('\n').expect("a tail") + 1;
            let dropped: usize = out[at..banner_end]
                .split(", ")
                .nth(1)
                .and_then(|part| part.split(' ').next())
                .and_then(|n| n.parse().ok())
                .expect("a count");
            let kept = out[..at].lines().count() + out[banner_end..].lines().count();
            assert_eq!(dropped, text.lines().count() - kept, "shift {shift}");
        }
    }

    #[test]
    fn a_byte_cut_whose_count_crosses_a_digit_boundary_stays_within_the_cap() {
        // 63 byte lines around 160 of them: the cut drops 99 or 100, so a
        // banner sized from one count can grow a digit after the cut is set.
        let cap = 4096;
        for lines in 150..175 {
            for shift in 0..64 {
                let body = vec!["y".repeat(63); lines].join("\n");
                let text = format!("{}\n{body}", "s".repeat(shift + 1));
                let out = truncate_chars(&text, Policy::Bytes(cap));
                assert!(
                    out.len() <= cap,
                    "{lines} lines, shift {shift}: {}",
                    out.len()
                );
            }
        }
    }

    #[test]
    fn a_line_cut_counts_every_line_it_drops_for_mixed_lengths() {
        // The reviewer's case, then a spread of random line lengths: the
        // banner's count is always the input's lines minus the ones kept.
        let mut texts = vec![
            (0..400)
                .map(|i| {
                    if i % 2 == 0 {
                        "a".repeat(24)
                    } else {
                        "b".repeat(87)
                    }
                })
                .collect::<Vec<_>>()
                .join("\n"),
        ];
        let mut seed: u64 = 7;
        for _ in 0..300 {
            let n = 150 + (seed % 300) as usize;
            let text = (0..n)
                .map(|_| {
                    seed = seed
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    "x".repeat(1 + (seed >> 33) as usize % 200)
                })
                .collect::<Vec<_>>()
                .join("\n");
            texts.push(text);
        }
        for text in &texts {
            let out = truncate_middle(text, Policy::Bytes(DEFAULT_OUTPUT_CAP));
            let Some(at) = out.find("Warning: truncated") else {
                continue;
            };
            let dropped: usize = out[at..]
                .split(", ")
                .nth(1)
                .and_then(|part| part.split(' ').next())
                .and_then(|n| n.parse().ok())
                .expect("a count");
            let kept = out.lines().count() - 1;
            assert_eq!(
                dropped,
                text.lines().count() - kept,
                "{} lines",
                text.lines().count()
            );
        }
    }

    /// The banner sizing loop never settled when
    /// the dropped count swung across a digit boundary (99 lines one pass,
    /// 100 the next, the banner one byte longer, back to 99...), so every
    /// tool result of that shape hung the turn. 191 lines of 42 bytes then
    /// 101 lines of 87 bytes under the default cap is one such input: the
    /// call must return, near the cap, with a count that is the lines this
    /// split really dropped.
    #[test]
    fn a_dropped_count_crossing_a_digit_boundary_still_returns_with_a_true_count() {
        let text = (0..292)
            .map(|i| "x".repeat(if i < 191 { 42 } else { 87 }))
            .collect::<Vec<_>>()
            .join("\n");
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = text.clone();
        std::thread::spawn(move || {
            let _ = tx.send(truncate_middle(&worker, Policy::Bytes(DEFAULT_OUTPUT_CAP)));
        });
        let out = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("truncate_middle returned in bounded passes");
        assert!(out.len() <= DEFAULT_OUTPUT_CAP, "at the cap: {}", out.len());
        let at = out.find("Warning: truncated").expect("the banner");
        let dropped: usize = out[at..]
            .split(", ")
            .nth(1)
            .and_then(|part| part.split(' ').next())
            .and_then(|n| n.parse().ok())
            .expect("a count");
        let kept = out.lines().count() - 1;
        assert_eq!(
            dropped,
            292 - kept,
            "the banner states this split's own count"
        );
    }

    /// A cap under the banner's own length keeps the banner alone, past the
    /// cap, and none of the text.
    #[test]
    fn a_cap_smaller_than_the_banner_keeps_the_banner_alone() {
        let text = "x".repeat(200);
        let out = truncate_middle(&text, Policy::Bytes(64));
        assert!(
            out.starts_with("Warning: truncated output (original size: 200 bytes"),
            "{out}"
        );
        assert!(!out.contains('x'), "{out}");
        assert_eq!(out.lines().count(), 1, "{out}");
    }

    /// A Windows `cmd /C` output: `lines()` strips each `\r`, so 8000 CRLF
    /// lines cost 16000 bytes against a 24000 byte text, the head and tail
    /// overlap, nothing counts as dropped, and the text once came back whole
    /// and over the cap.
    #[test]
    fn crlf_text_whose_line_costs_fit_the_cap_is_still_cut_to_it() {
        let text = "x\r\n".repeat(8000);
        let out = truncate_middle(&text, Policy::Bytes(DEFAULT_OUTPUT_CAP));
        assert!(out.len() <= DEFAULT_OUTPUT_CAP, "at the cap: {}", out.len());
        assert!(out.contains("original size: 24000 bytes"));
    }

    #[test]
    fn a_single_long_line_keeps_its_head_and_tail() {
        let text = format!("HEAD{}TAIL", "x".repeat(50_000));
        let out = truncate_middle(&text, Policy::Bytes(1000));
        assert!(out.len() <= 1000, "{}", out.len());
        assert!(out.starts_with("HEAD"), "{out}");
        assert!(out.ends_with("TAIL"), "{out}");
        assert!(out.contains("\nWarning: truncated output (original size: 50008 bytes"));
    }

    #[test]
    fn an_object_result_keeps_the_head_and_tail_of_its_long_text() {
        let text: Vec<String> = (0..2000).map(|i| format!("line {i}")).collect();
        let value = json!({"path": "big.md", "content": text.join("\n"), "total_lines": 2000});
        let out = truncate_value(&value, Policy::Bytes(2000));
        assert!(out.len() <= 2000, "{}", out.len());
        let parsed: Value = serde_json::from_str(&out).expect("still valid JSON");
        let content = parsed["content"].as_str().unwrap();
        assert!(content.starts_with("line 0\n"), "{content}");
        assert!(content.ends_with("line 1999"), "{content}");
        assert!(content.contains("lines dropped"));
        assert_eq!(parsed["path"], "big.md");
    }

    #[test]
    fn an_object_with_a_large_stdout_and_stderr_keeps_both_under_the_cap() {
        let stdout: Vec<String> = (0..20_000).map(|i| format!("out {i}")).collect();
        let stderr: Vec<String> = (0..10_000).map(|i| format!("err \"{i}\"")).collect();
        let value =
            json!({"exit_code": 1, "stdout": stdout.join("\n"), "stderr": stderr.join("\n")});
        let budget = 16 * 1024;
        let out = truncate_value(&value, Policy::Bytes(budget));
        assert!(out.len() <= budget, "{}", out.len());
        let parsed: Value = serde_json::from_str(&out).expect("still valid JSON");
        assert_eq!(parsed["exit_code"], 1);
        let (out_text, err_text) = (
            parsed["stdout"].as_str().unwrap(),
            parsed["stderr"].as_str().unwrap(),
        );
        assert!(out_text.starts_with("out 0\n") && out_text.ends_with("out 19999"));
        assert!(err_text.starts_with("err \"0\"\n") && err_text.ends_with("err \"9999\""));
        // Neither stream starves the other.
        assert!(out_text.len() > budget / 4 && err_text.len() > budget / 4);
    }

    #[test]
    fn a_short_field_beside_a_long_one_stays_whole() {
        let value = json!({"stdout": "x".repeat(100_000), "stderr": "warning: one line"});
        let out = truncate_value(&value, Policy::Bytes(4096));
        assert!(out.len() <= 4096, "{}", out.len());
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["stderr"], "warning: one line");
    }

    #[test]
    fn an_object_whose_other_fields_fill_the_cap_is_cut_as_text() {
        let items: Vec<Value> = (0..2000).map(|i| json!(i)).collect();
        let value = json!({"items": items, "note": "y".repeat(5000)});
        let out = truncate_value(&value, Policy::Bytes(1000));
        assert!(out.len() <= 1000, "{}", out.len());
        assert!(out.contains("Warning: truncated output"));
    }

    /// Sixty long strings under a 4 KiB cap leave each a share under the
    /// banner's length, which no field can honour: the object is cut as
    /// text once, under the cap, and never as JSON past it.
    #[test]
    fn an_object_whose_string_shares_are_under_the_banner_is_cut_as_text() {
        let map: serde_json::Map<String, Value> = (0..60)
            .map(|i| (format!("f{i}"), json!("z".repeat(1000))))
            .collect();
        let out = truncate_value(&Value::Object(map), Policy::Bytes(4096));
        assert!(out.len() <= 4096, "{}", out.len());
        assert!(serde_json::from_str::<Value>(&out).is_err(), "{out}");
        assert!(out.starts_with("{\"f0\":\"zzz"), "{out}");
        assert_eq!(out.matches("Warning: truncated output").count(), 1);
    }

    #[test]
    fn a_bytes_policy_banner_names_no_token_estimate() {
        let big = "x".repeat(10_000);
        let out = truncate_middle(&big, Policy::Bytes(100));
        assert!(!out.contains("tokens estimated"));
    }

    #[test]
    fn a_tokens_policy_banner_adds_the_token_estimate() {
        let big = "x".repeat(10_000);
        // 100 tokens is a 400 byte budget (Policy::byte_budget).
        let out = truncate_middle(&big, Policy::Tokens(100));
        assert!(out.len() <= 400 + 200, "stayed near the token budget");
        assert!(out.contains("original size: 10000 bytes"));
        assert!(out.contains("~2500 tokens estimated"));
    }

    #[test]
    fn a_json_array_over_budget_drops_whole_trailing_items_with_a_marker() {
        let items: Vec<Value> = (0..50).map(|i| json!({"n": i})).collect();
        let value = Value::Array(items);
        let out = truncate_value(&value, Policy::Bytes(60));
        let parsed: Value = serde_json::from_str(&out).expect("still valid JSON");
        let array = parsed.as_array().expect("still an array");
        // Every kept item is a whole, unmodified item, never a partial one.
        for item in &array[..array.len() - 1] {
            assert!(item.get("n").is_some(), "kept item is whole: {item}");
        }
        let marker = array.last().unwrap().as_str().expect("a marker string");
        assert!(
            marker.starts_with("[omitted ") && marker.ends_with(" items]"),
            "got {marker}"
        );
    }

    #[test]
    fn a_json_array_under_budget_is_returned_with_no_marker() {
        let items: Vec<Value> = (0..3).map(|i| json!({"n": i})).collect();
        let value = Value::Array(items.clone());
        let out = truncate_value(&value, Policy::Bytes(10_000));
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed, Value::Array(items));
    }

    #[test]
    fn a_head_tail_stream_keeps_its_ends_in_bounded_memory_and_states_the_real_size() {
        let mut kept = HeadTail::new(DEFAULT_OUTPUT_CAP);
        let mut whole = String::new();
        for n in 1..=200_000 {
            let line = format!("line {n}\n");
            kept.push(line.as_bytes());
            whole.push_str(&line);
        }
        assert!(kept.head.len() + kept.tail.len() <= 2 * DEFAULT_OUTPUT_CAP);
        let out = kept.render(DEFAULT_OUTPUT_CAP);
        assert!(out.len() <= DEFAULT_OUTPUT_CAP, "{}", out.len());
        assert!(out.starts_with("line 1\n") && out.ends_with("line 200000\n"));
        let banner = format!(
            "Warning: truncated output (original size: {} bytes, ",
            whole.len()
        );
        assert!(out.contains(&banner), "{out}");
        // Every line the render shows plus every line it says it dropped.
        let dropped: usize = out
            .split(" lines dropped)")
            .next()
            .and_then(|s| s.rsplit(' ').next())
            .and_then(|n| n.parse().ok())
            .unwrap();
        assert_eq!(out.lines().count() - 1 + dropped, 200_000);
        let mut small = HeadTail::new(DEFAULT_OUTPUT_CAP);
        small.push(b"short\n");
        assert_eq!(small.render(DEFAULT_OUTPUT_CAP), "short\n");
    }
}

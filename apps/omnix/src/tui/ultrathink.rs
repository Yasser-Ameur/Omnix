//! `ultrathink` (Claude Code 2.1.311's keyword): the word in a
//! message raises that turn to `xhigh`, or the candidate's highest effort
//! below it, never lowering the effort the turn would run at anyway. Pure, and the
//! desktop's copy in `composer.js` runs the same cases
//! (`ultrathink_cases.json`).

const WORD: &str = "ultrathink";

/// What encloses a word so it is quoted, not said: quotes and brackets,
/// each only when its closer is on the same line.
const ENCLOSURES: [(char, char); 8] = [
    ('"', '"'),
    ('\'', '\''),
    ('\u{201c}', '\u{201d}'),
    ('\u{2018}', '\u{2019}'),
    ('(', ')'),
    ('[', ']'),
    ('{', '}'),
    ('<', '>'),
];

/// The effort levels from lowest to highest.
const RANKS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "ultra"];

/// Whether `text` holds `ultrathink` as a standalone word in any ASCII
/// case, outside code, quotes, brackets, a path or a URL. Code is a
/// simplified reading of CommonMark: three or more backticks or tildes
/// opening a line (after at most three spaces) open a fence, also on the
/// text's last line, whose info string is then code too, unless a
/// backtick fence's info string holds a backtick; a later line opening
/// with a run of the same character at least as long, followed by nothing
/// but spaces or tabs, closes it, else it runs to the end. A fence may
/// interrupt a paragraph, as in CommonMark. Elsewhere a backtick run is a
/// span that only a run of the same length closes, across lines too, else
/// it is literal: `run ```` then `ultrathink` on the next line and ````
/// here` on the one after is such a span. Not modelled: a blank line
/// ending a span, and fences indented by a tab or four spaces. A quote or
/// bracket opens only when it closes on its line, so `5" screen` silences
/// nothing; an apostrophe inside a word (`don't`) opens no quote.
pub fn mentions(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if let Some(end) = block_fence_end(&chars, i) {
            i = end;
            continue;
        }
        if chars[i] == '`' {
            let run = run_of(&chars, i);
            i = span_end(&chars, i, run).unwrap_or(i + run);
            continue;
        }
        if let Some(end) = enclosure_end(&chars, i) {
            i = end + 1;
            continue;
        }
        if word_at(&chars, i) {
            return true;
        }
        i += 1;
    }
    false
}

/// How many of `chars[i]` run from `i`.
fn run_of(chars: &[char], i: usize) -> usize {
    chars[i..].iter().take_while(|&&b| b == chars[i]).count()
}

/// Whether `i` opens a line, after at most three spaces.
fn opens_line(chars: &[char], i: usize) -> bool {
    let spaces = chars[..i].iter().rev().take_while(|&&c| c == ' ').count();
    spaces <= 3 && (spaces == i || chars[i - spaces - 1] == '\n')
}

/// Just past a fenced code block opening at `i`: past the line of its
/// closing fence, or the text's end when none closes it; the text's end
/// also ends the opening line.
fn block_fence_end(chars: &[char], i: usize) -> Option<usize> {
    let c = chars[i];
    let run = run_of(chars, i);
    if !matches!(c, '`' | '~') || run < 3 || !opens_line(chars, i) {
        return None;
    }
    let eol = chars[i..]
        .iter()
        .position(|&d| d == '\n')
        .map_or(chars.len(), |j| i + j);
    if c == '`' && chars[i + run..eol].contains(&'`') {
        return None;
    }
    let mut line = eol + 1;
    while line < chars.len() {
        let stop = chars[line..]
            .iter()
            .position(|&d| d == '\n')
            .map_or(chars.len(), |j| line + j);
        let start = line + chars[line..stop].iter().take_while(|&&d| d == ' ').count();
        let closes = start - line <= 3
            && start < stop
            && chars[start] == c
            && run_of(chars, start) >= run
            && chars[start + run_of(chars, start)..stop]
                .iter()
                .all(|d| matches!(d, ' ' | '\t' | '\r'));
        if closes {
            return Some(stop);
        }
        line = stop + 1;
    }
    Some(chars.len())
}

/// Just past the backtick run of exactly `run` that closes the code span
/// opening at `i`, if one does.
fn span_end(chars: &[char], i: usize, run: usize) -> Option<usize> {
    let mut j = i + run;
    while j < chars.len() {
        let k = if chars[j] == '`' { run_of(chars, j) } else { 0 };
        if k == run {
            return Some(j + k);
        }
        j += k.max(1);
    }
    None
}

/// The closer's index of a quote or bracket opening at `i` and closing on
/// the same line; a bracket counts its own nesting.
fn enclosure_end(chars: &[char], i: usize) -> Option<usize> {
    let &(open, close) = ENCLOSURES.iter().find(|(o, _)| *o == chars[i])?;
    let alnum_at = |j: usize| chars.get(j).is_some_and(|c| c.is_alphanumeric());
    if open == '\'' && i > 0 && alnum_at(i - 1) {
        return None;
    }
    let mut depth = 0;
    for (j, &c) in chars.iter().enumerate().skip(i + 1) {
        if c == '\n' {
            return None;
        }
        if c == close && (open != '\'' || !alnum_at(j + 1)) {
            if depth == 0 {
                return Some(j);
            }
            depth -= 1;
        } else if c == open && open != close {
            depth += 1;
        }
    }
    None
}

/// Whether the keyword starts at `i` and stands alone: no word, path,
/// flag, tag or query character either side, no file extension after it,
/// and no `://` in its whitespace delimited token.
fn word_at(chars: &[char], i: usize) -> bool {
    let end = i + WORD.len();
    if end > chars.len()
        || !chars[i..end]
            .iter()
            .zip(WORD.chars())
            .all(|(a, b)| a.to_ascii_lowercase() == b)
    {
        return false;
    }
    let joined = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '/' | '\\');
    let at = |j: Option<usize>| j.and_then(|j| chars.get(j)).copied();
    let before = at(i.checked_sub(1));
    // A dot before is a hidden file or a field, unless it ends an ellipsis.
    let dot_ok = before == Some('.') && at(i.checked_sub(2)) == Some('.');
    let bad_before = before.is_some_and(|c| {
        joined(c) || matches!(c, '@' | '$' | '~' | '=' | '#' | '?') || (c == '.' && !dot_ok)
    });
    let after = at(Some(end));
    let extension = after == Some('.') && at(Some(end + 1)).is_some_and(char::is_alphanumeric);
    let start = chars[..i]
        .iter()
        .rposition(|c| c.is_whitespace())
        .map_or(0, |j| j + 1);
    let stop = chars[end..]
        .iter()
        .position(|c| c.is_whitespace())
        .map_or(chars.len(), |j| end + j);
    let url = chars[start..stop].windows(3).any(|w| w == [':', '/', '/']);
    !bad_before && !after.is_some_and(joined) && !extension && !url
}

/// The level an `ultrathink` turn asks for: `xhigh`, or as Claude Code's
/// model-config falls back for a model without it, the highest listed
/// level below it (`high`, `medium`, `low`), never `max` or `ultra`.
pub fn level(efforts: &[String]) -> Option<&'static str> {
    ["xhigh", "high", "medium", "low"]
        .into_iter()
        .find(|l| efforts.iter().any(|e| e == l))
}

/// Whether `level` ranks above `current`, the effort the turn would run
/// at without the keyword (none, or a word off the scale, ranks lowest).
pub fn raises(level: &str, current: Option<&str>) -> bool {
    let rank = |e: &str| RANKS.iter().position(|r| *r == e);
    rank(level) > current.and_then(rank)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn effort(text: &str, efforts: &[String]) -> Option<&'static str> {
        if mentions(text) { level(efforts) } else { None }
    }

    fn efforts(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// The cases `apps/omnix-desktop/dev/diff_test.mjs` reads too, so the
    /// two detectors cannot drift apart.
    #[test]
    fn every_shared_case_fires_or_not_as_the_fixture_says() {
        let cases: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("ultrathink_cases.json")).unwrap();
        let wrong: Vec<(&str, bool)> = cases
            .iter()
            .map(|c| (c["text"].as_str().unwrap(), c["fires"].as_bool().unwrap()))
            .filter(|(text, fires)| mentions(text) != *fires)
            .collect();
        assert!(wrong.is_empty(), "{wrong:?}");
        assert_eq!(
            effort("think about ultrathink", &efforts(&["high", "xhigh"])),
            Some("xhigh")
        );
    }

    #[test]
    fn the_keyword_only_raises_an_effort_never_lowers_one() {
        assert!(raises("xhigh", None));
        assert!(raises("xhigh", Some("high")));
        assert!(raises("high", Some("minimal")));
        assert!(!raises("xhigh", Some("xhigh")));
        assert!(!raises("xhigh", Some("max")));
        assert!(!raises("max", Some("ultra")));
    }

    #[test]
    fn the_level_falls_back_below_xhigh_never_above_it() {
        // Claude Code's model-config: an unsupported level runs as the
        // highest supported one at or below it, never above.
        assert_eq!(
            level(&efforts(&["low", "medium", "high", "max"])),
            Some("high")
        );
        assert_eq!(
            level(&efforts(&["low", "high", "max", "ultra"])),
            Some("high")
        );
        assert_eq!(level(&efforts(&["low", "medium", "high"])), Some("high"));
        assert_eq!(level(&efforts(&["low"])), Some("low"));
        assert_eq!(level(&efforts(&["max"])), None);
    }

    #[test]
    fn a_candidate_with_no_efforts_gets_none() {
        assert_eq!(effort("ultrathink", &[]), None);
    }
}

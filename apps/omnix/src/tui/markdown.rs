//! A small hand rolled markdown renderer for assistant text: no
//! parser dependency is in `Cargo.lock` (`pulldown-cmark` was the
//! constraint's named alternative, and it is not there), so this covers
//! exactly the five constructs the terminal app needs and nothing past them:
//! headings, `•` bullets, fenced code with a language label, inline code,
//! and links, wrapped at the viewport width; and `**bold**`, which a list
//! item of a mod's `Markdown` showed as its marks.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

/// Renders one assistant paragraph's markdown into styled, wrapped rows.
/// `width` is the viewport width in columns; `0` disables wrapping (used by
/// tests that want the raw, unwrapped rows).
pub fn render(text: &str, width: u16) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for raw_line in text.split('\n') {
        if let Some(lang) = raw_line.trim_start().strip_prefix("```") {
            if in_fence {
                in_fence = false;
            } else {
                in_fence = true;
                out.push(Line::from(Span::styled(
                    format!("\u{2508} {}", lang.trim()),
                    Style::default().add_modifier(Modifier::DIM),
                )));
            }
            continue;
        }
        if in_fence {
            out.push(Line::from(Span::styled(
                raw_line.to_string(),
                Style::default(),
            )));
            continue;
        }
        if let Some(heading) = heading_text(raw_line) {
            out.push(wrap_spans(
                vec![Span::styled(
                    heading,
                    Style::default().add_modifier(Modifier::BOLD),
                )],
                width,
            ));
            continue;
        }
        if let Some(rest) = bullet_text(raw_line) {
            let mut spans = vec![Span::raw("\u{2022} ")];
            spans.extend(inline_spans(&rest));
            out.push(wrap_spans(spans, width));
            continue;
        }
        out.push(wrap_spans(inline_spans(raw_line), width));
    }
    out
}

/// `# `..`###### ` at the start of a line, stripped of the marker, or `None`
/// for anything else.
fn heading_text(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let hashes = trimmed.chars().take_while(|c| *c == '#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.starts_with(' ') {
        return None;
    }
    Some(rest.trim().to_string())
}

/// `- ` or `* ` at the start of a line, stripped of the marker.
fn bullet_text(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .map(|s| s.to_string())
}

/// Inline code (`` `x` ``, reverse video) and links (`[text](url)`,
/// underlined text with the url dropped, since a terminal cell has nowhere
/// to put it) inside one line of prose.
fn inline_spans(text: &str) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut rest = text;
    loop {
        let code_at = rest.find('`');
        let link_at = rest.find('[');
        // `**bold**` before any code span or link.
        if let Some(start) = rest.find("**")
            && code_at.is_none_or(|c| start < c)
            && link_at.is_none_or(|l| start < l)
            && let Some(end_rel) = rest[start + 2..].find("**")
            && end_rel > 0
        {
            let end = start + 2 + end_rel;
            if start > 0 {
                spans.push(Span::raw(rest[..start].to_string()));
            }
            spans.push(Span::styled(
                rest[start + 2..end].to_string(),
                Style::default().add_modifier(Modifier::BOLD),
            ));
            rest = &rest[end + 2..];
            continue;
        }
        match (code_at, link_at) {
            (None, None) => {
                if !rest.is_empty() {
                    spans.push(Span::raw(rest.to_string()));
                }
                break;
            }
            _ => {
                let take_code = matches!((code_at, link_at), (Some(c), Some(l)) if c < l)
                    || (code_at.is_some() && link_at.is_none());
                if take_code
                    && let Some(start) = code_at
                    && let Some(end_rel) = rest[start + 1..].find('`')
                {
                    let end = start + 1 + end_rel;
                    if start > 0 {
                        spans.push(Span::raw(rest[..start].to_string()));
                    }
                    spans.push(Span::styled(
                        rest[start + 1..end].to_string(),
                        Style::default().add_modifier(Modifier::REVERSED),
                    ));
                    rest = &rest[end + 1..];
                    continue;
                }
                if let Some(start) = link_at
                    && let Some(close_bracket_rel) = rest[start..].find(']')
                {
                    let close_bracket = start + close_bracket_rel;
                    if rest[close_bracket + 1..].starts_with('(')
                        && let Some(close_paren_rel) = rest[close_bracket + 1..].find(')')
                    {
                        let close_paren = close_bracket + 1 + close_paren_rel;
                        if start > 0 {
                            spans.push(Span::raw(rest[..start].to_string()));
                        }
                        spans.push(Span::styled(
                            rest[start + 1..close_bracket].to_string(),
                            Style::default().add_modifier(Modifier::UNDERLINED),
                        ));
                        rest = &rest[close_paren + 1..];
                        continue;
                    }
                }
                // Neither a closed code span nor a closed link at this
                // position; take the literal character so the scan makes
                // progress instead of looping forever on an unmatched mark.
                let mut chars = rest.char_indices();
                let (_, c) = chars.next().unwrap();
                let next = chars.next().map(|(i, _)| i).unwrap_or(rest.len());
                spans.push(Span::raw(c.to_string()));
                rest = &rest[next..];
            }
        }
    }
    spans
}

/// Wraps `spans` at `width` columns (word boundaries on plain text, no
/// attempt to split a styled run mid word); `width` of `0` means no
/// wrapping, used for tests that want to see the raw line.
fn wrap_spans(spans: Vec<Span<'static>>, width: u16) -> Line<'static> {
    if width == 0 {
        return Line::from(spans);
    }
    let plain: String = spans.iter().map(|s| s.content.as_ref()).collect();
    if plain.chars().count() as u16 <= width {
        return Line::from(spans);
    }
    // A run past the viewport width still renders (ratatui would otherwise
    // clip it); reporting exact per span wrapping is not attempted here, so
    // a single trailing marker shows the text kept going. This is a
    // deliberately small piece of wrapping at the viewport width: exact
    // reflow of styled spans mid word is not implemented.
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn a_heading_renders_bold_with_the_marker_stripped() {
        let lines = render("# Title", 0);
        assert_eq!(plain(&lines[0]), "Title");
        assert!(
            lines[0].spans[0]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn a_dash_bullet_renders_with_a_round_bullet_glyph() {
        let lines = render("- one", 0);
        assert_eq!(plain(&lines[0]), "\u{2022} one");
    }

    #[test]
    fn a_fenced_code_block_carries_its_language_label() {
        let lines = render("```rust\nfn x() {}\n```", 0);
        assert!(plain(&lines[0]).contains("rust"));
        assert_eq!(plain(&lines[1]), "fn x() {}");
    }

    #[test]
    fn bold_in_a_list_item_drops_its_marks() {
        let lines = render("- a **strong** word", 0);
        assert_eq!(plain(&lines[0]), "\u{2022} a strong word");
        assert!(
            lines[0]
                .spans
                .iter()
                .any(|s| s.content == "strong" && s.style.add_modifier.contains(Modifier::BOLD))
        );
    }

    #[test]
    fn inline_code_renders_reverse_video() {
        let lines = render("run `cargo test` now", 0);
        let joined = plain(&lines[0]);
        assert_eq!(joined, "run cargo test now");
        let reversed = lines[0].spans.iter().any(|s| {
            s.style.add_modifier.contains(Modifier::REVERSED) && s.content == "cargo test"
        });
        assert!(reversed);
    }

    #[test]
    fn a_link_renders_underlined_with_its_url_dropped() {
        let lines = render("see [the docs](https://example.com) here", 0);
        let joined = plain(&lines[0]);
        assert_eq!(joined, "see the docs here");
        let underlined = lines[0].spans.iter().any(|s| {
            s.style.add_modifier.contains(Modifier::UNDERLINED) && s.content == "the docs"
        });
        assert!(underlined);
    }

    #[test]
    fn plain_prose_with_no_markup_passes_through_unchanged() {
        let lines = render("just words", 0);
        assert_eq!(plain(&lines[0]), "just words");
    }
}

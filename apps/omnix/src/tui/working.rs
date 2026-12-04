//! The working indicator, as Codex draws it: a `•` bullet
//! plus a shimmering header word while a turn is in flight, degrading to
//! static dim text on a terminal that cannot show truecolor, or when the
//! user asked for less motion (`NO_COLOR`, this project's own
//! `OMNIX_REDUCED_MOTION`), matching DESIGN.md's motion section ("under
//! prefers-reduced-motion every duration is 0"). Claude Code's rotating
//! verbs are not adopted; Codex's one fixed word, "Working", is.

use std::time::Duration;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

/// The one word Codex shimmers (`status_indicator_widget.rs`'s default).
pub const HEADER_WORD: &str = "Working";

/// One sweep of the brightness band across the word, Codex's own period.
pub const PERIOD: Duration = Duration::from_secs(2);

/// Whether the shimmer may animate at all. `colorterm` is the raw
/// `COLORTERM` environment value; a terminal only advertises 24 bit colour
/// through it, so anything else falls back to the static path rather than
/// guess. `no_color` and `reduced_motion` are the two opt outs, both
/// checked before truecolor so either one alone is enough to go static.
pub fn shimmer_enabled(colorterm: Option<&str>, no_color: bool, reduced_motion: bool) -> bool {
    if no_color || reduced_motion {
        return false;
    }
    matches!(
        colorterm,
        Some(v) if v.eq_ignore_ascii_case("truecolor") || v.eq_ignore_ascii_case("24bit")
    )
}

/// Reads the two environment variables `shimmer_enabled` needs from the
/// process environment, so `app.rs` does not have to know their names.
pub fn shimmer_enabled_from_env() -> bool {
    let colorterm = std::env::var("COLORTERM").ok();
    let no_color = std::env::var("NO_COLOR").is_ok();
    let reduced_motion = std::env::var("OMNIX_REDUCED_MOTION").is_ok();
    shimmer_enabled(colorterm.as_deref(), no_color, reduced_motion)
}

/// Renders `word` as spans: a sweeping brightness band when `enabled`, a
/// single dim, unanimated span otherwise. `elapsed` is the time since the
/// turn started; only its position within one `PERIOD` matters.
pub fn render(word: &str, elapsed: Duration, enabled: bool) -> Vec<Span<'static>> {
    if word.is_empty() {
        return Vec::new();
    }
    if !enabled {
        return vec![Span::styled(
            word.to_string(),
            Style::default().add_modifier(Modifier::DIM),
        )];
    }
    let phase = (elapsed.as_secs_f64() % PERIOD.as_secs_f64()) / PERIOD.as_secs_f64();
    let len = word.chars().count().max(1) as f64;
    word.chars()
        .enumerate()
        .map(|(i, c)| {
            let position = i as f64 / len;
            let raw = (position - phase).abs();
            let distance = raw.min(1.0 - raw);
            let brightness = (1.0 - (distance * 2.0).min(1.0)) as f32;
            let base = 90.0f32;
            let level = (base + brightness * (255.0 - base)).round() as u8;
            Span::styled(
                c.to_string(),
                Style::default().fg(Color::Rgb(level, level, level)),
            )
        })
        .collect()
}

/// The exact line the tests check verbatim: `Working (4s • esc to
/// interrupt)`, with a token count appended once the server has sent usage
/// (`· {tokens} tok`, kept out of the base string so the literal case stays
/// exactly Codex's own line).
pub fn suffix(elapsed: Duration, tokens: Option<u64>) -> String {
    let seconds = elapsed.as_secs();
    match tokens {
        Some(n) => format!(" ({seconds}s \u{2022} esc to interrupt \u{2022} {n} tok)"),
        None => format!(" ({seconds}s \u{2022} esc to interrupt)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_base_working_line_matches_the_spec_verbatim() {
        let line = format!("{HEADER_WORD}{}", suffix(Duration::from_secs(4), None));
        assert_eq!(line, "Working (4s \u{2022} esc to interrupt)");
    }

    #[test]
    fn a_token_count_appends_once_usage_has_been_seen() {
        let line = format!("{HEADER_WORD}{}", suffix(Duration::from_secs(4), Some(123)));
        assert_eq!(
            line,
            "Working (4s \u{2022} esc to interrupt \u{2022} 123 tok)"
        );
    }

    #[test]
    fn no_color_forces_the_static_path_even_on_a_truecolor_terminal() {
        assert!(!shimmer_enabled(Some("truecolor"), true, false));
    }

    #[test]
    fn reduced_motion_forces_the_static_path_even_on_a_truecolor_terminal() {
        assert!(!shimmer_enabled(Some("truecolor"), false, true));
    }

    #[test]
    fn a_non_truecolor_terminal_never_shimmers() {
        assert!(!shimmer_enabled(Some("256color"), false, false));
        assert!(!shimmer_enabled(None, false, false));
    }

    #[test]
    fn truecolor_with_no_opt_out_shimmers() {
        assert!(shimmer_enabled(Some("truecolor"), false, false));
    }

    #[test]
    fn disabled_render_returns_one_dim_span_with_no_animation() {
        let spans = render("Working", Duration::from_secs(1), false);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].content, "Working");
        assert!(spans[0].style.add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn enabled_render_produces_one_span_per_character() {
        let spans = render("Working", Duration::from_millis(500), true);
        assert_eq!(spans.len(), "Working".chars().count());
    }
}

//! The welcome cell: shown once, as the transcript's first rows
//! in muted ink until anything streams in, with no border of its own.
//! Codex has no dedicated welcome cell text of its own to copy, so this
//! copies no exact Codex string, and
//! carries what DESIGN.md's rail motif and
//! `docs/omnix.md` 4.11 both call for: the rail mark in three lines of
//! glyphs, the product name and version, the model and working directory,
//! and the three key hints a first time user needs (`/` for commands, `?`
//! for shortcuts, Ctrl+C to quit).

/// The rail mark (`assets/rail.svg`'s shape: one line in, three candidates
/// fanning out, the answering one solid, the other two ending at a dot) as
/// three rows of glyphs, with a plain ASCII fallback for a non UTF-8
/// terminal.
pub fn rail_glyph(utf8: bool) -> [String; 3] {
    if utf8 {
        [
            "\u{2500}\u{2500}\u{2510}".to_string(),
            "  \u{251c}\u{2500}\u{2500}\u{25cf}".to_string(),
            "\u{2500}\u{2500}\u{2518}".to_string(),
        ]
    } else {
        ["--,".to_string(), "  |--o".to_string(), "--'".to_string()]
    }
}

/// The three key hints a first time user needs, in the order the composer
/// and footer teach them: the slash popup, the shortcut table, quitting.
pub fn key_hints() -> &'static str {
    "/ for commands \u{2022} ? for shortcuts \u{2022} ctrl+c to quit"
}

/// `path` cut from its start to at most `max` characters at a separator,
/// an ellipsis in place of what went (never mid word).
pub fn elide_path(path: &str, max: usize) -> String {
    if path.chars().count() <= max {
        return path.to_string();
    }
    let sep = if path.contains('\\') { '\\' } else { '/' };
    let parts: Vec<&str> = path.split(sep).collect();
    for start in 1..parts.len() {
        let tail = parts[start..].join(&sep.to_string());
        let shown = format!("\u{2026}{sep}{tail}");
        if shown.chars().count() <= max {
            return shown;
        }
    }
    format!("\u{2026}{sep}{}", parts.last().copied().unwrap_or_default())
}

/// The welcome cell's body, one line per row: the rail glyph rows, a blank
/// separator, the product line, the model and directory line, and the key
/// hints. `app.rs` draws these as the transcript's first rows; this
/// function stays free of ratatui's widget types so it is plain to test.
pub fn body_lines(version: &str, model_line: &str, directory: &str, utf8: bool) -> Vec<String> {
    let rail = rail_glyph(utf8);
    vec![
        rail[0].clone(),
        rail[1].clone(),
        rail[2].clone(),
        String::new(),
        format!("omnix v{version}"),
        format!("{model_line} \u{2022} {directory}"),
        key_hints().to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_body_names_the_product_version_model_and_directory() {
        let lines = body_lines(
            "0.2.0",
            "anthropic/claude-sonnet-5",
            "/home/me/project",
            true,
        );
        assert!(lines.iter().any(|l| l == "omnix v0.2.0"));
        assert!(
            lines
                .iter()
                .any(|l| l.contains("anthropic/claude-sonnet-5") && l.contains("/home/me/project"))
        );
    }

    #[test]
    fn the_key_hints_name_the_slash_popup_the_shortcut_table_and_quitting() {
        let hints = key_hints();
        assert!(hints.contains("/ for commands"));
        assert!(hints.contains("? for shortcuts"));
        assert!(hints.contains("ctrl+c to quit"));
    }

    #[test]
    fn the_rail_glyph_falls_back_to_ascii_on_a_non_utf8_terminal() {
        let glyph = rail_glyph(false);
        for row in &glyph {
            assert!(row.is_ascii());
        }
    }

    #[test]
    fn a_long_directory_is_cut_at_a_separator() {
        assert_eq!(elide_path("/a/b", 20), "/a/b");
        assert_eq!(
            elide_path("C:\\Users\\me\\projects\\omnix\\apps", 20),
            "\u{2026}\\omnix\\apps"
        );
        assert_eq!(
            elide_path("/home/me/a-very-long-folder", 10),
            "\u{2026}/a-very-long-folder"
        );
    }

    #[test]
    fn the_rail_glyph_is_exactly_three_rows() {
        assert_eq!(rail_glyph(true).len(), 3);
        assert_eq!(rail_glyph(false).len(), 3);
    }
}

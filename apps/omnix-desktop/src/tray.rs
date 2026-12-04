//! The tray icon: the rail mark, tinted `--pet` amber, as raw RGBA pixels
//! so no image decoding crate is needed. 4.12 asks for six tinted variants
//! generated at build from `assets/rail.svg` "only if a pure Rust path
//! exists without new heavy crates, otherwise one icon and the state in the
//! tooltip, say which": rasterising an SVG in the build needs a real
//! renderer (`resvg` or similar), the "new heavy crate" this rule rules out.
//! So `dev/make_icon.py` renders `assets/rail.svg` once, offline, into
//! `icons/tray-32.rgba` beside the app icons, this file
//! embeds those bytes, and the mascot's state and glyph go in the tooltip
//! text (`mascot::PetState::from_event` and `mascot::glyph`), the
//! documented fallback branch. One icon, no light and dark variants.

use omnix::mascot::{self, PetState};

const SIZE: u32 = 32;

/// `assets/rail.svg` at 32 px, rendered by `dev/make_icon.py`: rows of
/// RGBA, every mark pixel the `--pet` amber (`#E0A63A`) DESIGN.md defaults
/// to, the background transparent.
const RAIL_RGBA: &[u8; (SIZE * SIZE * 4) as usize] = include_bytes!("../icons/tray-32.rgba");

pub fn rail_icon_rgba() -> Vec<u8> {
    RAIL_RGBA.to_vec()
}

/// The tooltip text: the state's name (never the mood) and its terminal
/// glyph, so the tray tells the same truth the status line does (`mascot.rs`,
/// DESIGN.md "Voice": "a state is a fact, not a mood").
pub fn tooltip_for(state: PetState) -> String {
    format!(
        "Omnix: {} {}",
        tooltip_name(state),
        mascot::glyph(state, 0, true)
    )
}

fn tooltip_name(state: PetState) -> &'static str {
    match state {
        PetState::Idle => "idle",
        PetState::Thinking => "thinking",
        PetState::Tool => "running a tool",
        PetState::Waiting => "waiting on you",
        PetState::Done => "done",
        PetState::Error => "error",
    }
}

/// The state's filename slug, the same string `ui/pet/<skin>/<slug>.png`
/// uses (`assets/pet/strips`), so the overlay panel and this tray module
/// name a state identically instead of each inventing its own spelling.
pub fn state_slug(state: PetState) -> &'static str {
    match state {
        PetState::Idle => "idle",
        PetState::Thinking => "thinking",
        PetState::Tool => "tool",
        PetState::Waiting => "waiting",
        PetState::Done => "done",
        PetState::Error => "error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_icon_buffer_is_exactly_width_times_height_times_four_bytes() {
        let buf = rail_icon_rgba();
        assert_eq!(buf.len(), (SIZE * SIZE * 4) as usize);
    }

    #[test]
    // `as_chunks` (the lint's suggested fixed-size alternative) is still
    // unstable on this toolchain; `chunks_exact` is the stable equivalent.
    #[allow(clippy::chunks_exact_to_as_chunks)]
    fn the_icon_draws_at_least_one_opaque_pixel_of_the_pet_amber() {
        let buf = rail_icon_rgba();
        let drawn = buf.chunks_exact(4).any(|px| px == [0xE0, 0xA6, 0x3A, 255]);
        assert!(drawn, "expected at least one fully opaque amber pixel");
    }

    #[test]
    fn the_tray_icon_is_rail_svg_with_its_end_dots_and_curved_tines() {
        let buf = rail_icon_rgba();
        let alpha = |x: u32, y: u32| buf[((y * SIZE + x) * 4 + 3) as usize];
        // The two skipped candidates' dots at (21.5, 8) and (21.5, 24), and
        // the solid line's far end at x 28: drawn.
        assert!(alpha(21, 8) > 200 && alpha(21, 24) > 200 && alpha(28, 16) > 200);
        // Where a straight fan from the fork would run, nothing.
        assert!(alpha(20, 4) < 16 && alpha(20, 12) < 16);
    }

    #[test]
    fn every_state_gets_a_distinct_tooltip_naming_the_state_not_a_mood() {
        use std::collections::HashSet;
        let states = [
            PetState::Idle,
            PetState::Thinking,
            PetState::Tool,
            PetState::Waiting,
            PetState::Done,
            PetState::Error,
        ];
        let tooltips: HashSet<_> = states.iter().map(|s| tooltip_for(*s)).collect();
        assert_eq!(tooltips.len(), states.len());
        assert!(tooltip_for(PetState::Waiting).contains("waiting on you"));
    }
}

/// The state the mascot is in now, as `omnix://mascot` carries it: the
/// overlay panel asks once it listens, since the event comes only on a
/// change. Reads memory only, so it stays sync.
#[tauri::command]
pub fn mascot_state(state: tauri::State<crate::state::AppState>) -> serde_json::Value {
    let now = *state.mascot.lock().unwrap();
    serde_json::json!({"state": state_slug(now), "bubble": mascot::bubble(now)})
}

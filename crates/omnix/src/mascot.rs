//! The mascot: six states, fixed for every skin, driven only by the run's
//! own events (`docs/omnix.md` 4.14). Clippy failed by interrupting the
//! user regardless of relevance and by tuning itself only for first use;
//! this state machine never initiates anything, it only reports what the
//! run already did.

use std::path::Path;
use std::time::{Duration, Instant};

/// The six states, fixed across every skin so the language is learned once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PetState {
    Idle,
    Thinking,
    Tool,
    Waiting,
    Done,
    Error,
}

/// Done holds this long before falling back to idle (`docs/omnix.md` 4.14
/// names the six states; the hold keeps a flash of "done" readable).
const DONE_HOLD: Duration = Duration::from_secs(2);

/// Frames advance at this rate in both the terminal and the webview, so one
/// sprite sheet and one glyph table serve both surfaces (4.14, DESIGN.md).
const FRAMES_PER_SECOND: u32 = 8;

impl PetState {
    /// Maps one server event name (`docs/omnix.md` 4.10) to the state it
    /// drives. Returns `None` for an event the pet does not react to, so a
    /// new event type never panics the mascot, it just stays put.
    pub fn from_event(event_type: &str) -> Option<PetState> {
        match event_type {
            "text.delta" | "reasoning" => Some(PetState::Thinking),
            "tool.call" => Some(PetState::Tool),
            "tool.result" => Some(PetState::Thinking),
            "approval.needed" => Some(PetState::Waiting),
            "turn.done" => Some(PetState::Done),
            "error" => Some(PetState::Error),
            _ => None,
        }
    }

    /// A parked call answered: the pet returns to thinking, the same state
    /// a tool result leaves it in, because the run resumes from there.
    pub fn on_decision(&mut self) {
        *self = PetState::Thinking;
    }

    /// Done falls back to idle after `DONE_HOLD`; every other state is
    /// sticky until the next event or decision moves it. Nothing else may
    /// call this: the pet never wakes itself for any other reason.
    pub fn tick(&mut self, held_since: Instant, now: Instant) {
        if *self == PetState::Done && now.duration_since(held_since) >= DONE_HOLD {
            *self = PetState::Idle;
        }
    }
}

/// The state's colour, one token per state (DESIGN.md `## Colour`); error
/// keeps its danger tone whatever the skin, so it never quietly blends in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Ink,
    Ink3,
    Wait,
    Ok,
    Danger,
}

pub fn colour(state: PetState) -> Tone {
    match state {
        PetState::Idle => Tone::Ink3,
        PetState::Thinking => Tone::Ink,
        PetState::Tool => Tone::Ink,
        PetState::Waiting => Tone::Wait,
        PetState::Done => Tone::Ok,
        PetState::Error => Tone::Danger,
    }
}

/// Whether the frame clock is frozen on frame 0, per
/// `OMNIX_REDUCED_MOTION=1` in the terminal; the desktop overlay reads
/// `prefers-reduced-motion` itself (`docs/omnix.md` 4.14; DESIGN.md
/// `## Motion`).
pub fn reduced_motion() -> bool {
    std::env::var("OMNIX_REDUCED_MOTION").as_deref() == Ok("1")
}

/// The frame index into a `frames` long loop at 8 frames a second, counted
/// from `since`. Always 0 under reduced motion, so a spinner freezes on its
/// idle glyph instead of animating.
pub fn frame(now: Instant, since: Instant, frames: u32) -> u32 {
    if frames == 0 || reduced_motion() {
        return 0;
    }
    let elapsed = now.duration_since(since).as_secs_f64();
    let advanced = (elapsed * FRAMES_PER_SECOND as f64) as u64;
    (advanced % frames as u64) as u32
}

const BRAILLE_SPINNER: [&str; 4] = ["⠋", "⠙", "⠹", "⠸"];
const ASCII_SPINNER: [&str; 4] = ["|", "/", "-", "\\"];

/// The terminal glyph for a state, at the given frame, in the given
/// character set. `unicode: false` never emits a byte outside ASCII, for a
/// terminal that cannot render braille (`docs/omnix.md` 4.11, 4.14).
pub fn glyph(state: PetState, frame_index: u32, unicode: bool) -> &'static str {
    match (state, unicode) {
        (PetState::Idle, true) => "\u{00b7}",
        (PetState::Idle, false) => ".",
        (PetState::Thinking, true) => BRAILLE_SPINNER[frame_index as usize % BRAILLE_SPINNER.len()],
        (PetState::Thinking, false) => ASCII_SPINNER[frame_index as usize % ASCII_SPINNER.len()],
        (PetState::Tool, true) => "\u{2699}",
        (PetState::Tool, false) => "*",
        (PetState::Waiting, true) => "!",
        (PetState::Waiting, false) => "!",
        (PetState::Done, true) => "\u{2713}",
        (PetState::Done, false) => "ok",
        (PetState::Error, true) => "\u{2717}",
        (PetState::Error, false) => "x",
    }
}

/// The one short line the overlay may show next to the mascot for a state,
/// Codex Pets' status bubble without the pet ever narrating on its own
/// (`docs/omnix.md` 4.14, DESIGN.md "Never exclaim, never apologise, never narrate
/// the mascot"). `Idle` and `Thinking` get no bubble: idle has nothing to
/// report, and thinking already has its own spinner glyph, so a bubble
/// there would just repeat the state twice.
pub fn bubble(state: PetState) -> Option<&'static str> {
    match state {
        PetState::Idle | PetState::Thinking => None,
        PetState::Tool => Some("working"),
        PetState::Waiting => Some("needs you"),
        PetState::Done => Some("done"),
        PetState::Error => Some("failed"),
    }
}

/// How many frames the terminal glyph spinners cycle through
/// (`BRAILLE_SPINNER`/`ASCII_SPINNER`'s own length): the sheet contract's 8
/// columns are the webview's frame count, the terminal's is this.
pub const TERMINAL_SPINNER_FRAMES: u32 = 4;

/// A state's name as `/pet` and any other terminal surface should print it;
/// kept in one place so a new state cannot get a name in one spot and not
/// the other.
fn state_name(state: PetState) -> &'static str {
    match state {
        PetState::Idle => "idle",
        PetState::Thinking => "thinking",
        PetState::Tool => "tool",
        PetState::Waiting => "waiting",
        PetState::Done => "done",
        PetState::Error => "error",
    }
}

/// The `/pet` command's one transcript line: the glyph at the running
/// frame, the state's name, and its bubble when the state has one, the way
/// `/model` prints the last route on one line rather than opening a panel.
pub fn pet_line(state: PetState, frame_index: u32, unicode: bool) -> String {
    let head = format!(
        "{} {}",
        glyph(state, frame_index, unicode),
        state_name(state)
    );
    match bubble(state) {
        Some(text) => format!("{head} {text}"),
        None => head,
    }
}

/// An accessory layered on top of any species or palette, so the state
/// vocabulary stays put while the look changes (`docs/omnix.md` 4.14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accessory {
    None,
    Hat,
    Scarf,
    Glasses,
}

/// The wait amber from DESIGN.md, the default when `pet.toml` sets no
/// palette of its own.
const DEFAULT_PALETTE: &str = "#E0A63A";

/// The user's chosen look: a palette and an optional accessory. Species is
/// a later customisation axis (`docs/omnix.md` 4.14 says so explicitly).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skin {
    pub palette: String,
    pub accessory: Option<Accessory>,
}

impl Default for Skin {
    fn default() -> Skin {
        Skin {
            palette: DEFAULT_PALETTE.to_string(),
            accessory: None,
        }
    }
}

/// Why `load` fell back to the default skin, so a caller (`omnix doctor`)
/// can say why instead of silently showing the default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkinLoadError {
    Missing,
    Unreadable(String),
    Malformed(String),
    BadPalette(String),
}

fn parse_accessory(name: &str) -> Option<Accessory> {
    match name {
        "none" => Some(Accessory::None),
        "hat" => Some(Accessory::Hat),
        "scarf" => Some(Accessory::Scarf),
        "glasses" => Some(Accessory::Glasses),
        _ => None,
    }
}

fn is_hex_colour(value: &str) -> bool {
    let hex = match value.strip_prefix('#') {
        Some(rest) => rest,
        None => return false,
    };
    (hex.len() == 6 || hex.len() == 3) && hex.chars().all(|c| c.is_ascii_hexdigit())
}

/// Reads `<home>/.omnix/pet.toml`. A missing or malformed file, or a
/// palette that is not a hex colour, is not fatal: the caller gets the
/// default skin plus the reason (`docs/omnix.md` 4.14).
pub fn load(home: &Path) -> (Skin, Option<SkinLoadError>) {
    let path = home.join(".omnix").join("pet.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) => {
            let reason = if err.kind() == std::io::ErrorKind::NotFound {
                SkinLoadError::Missing
            } else {
                SkinLoadError::Unreadable(err.to_string())
            };
            return (Skin::default(), Some(reason));
        }
    };
    let value: toml::Value = match toml::from_str(&text) {
        Ok(value) => value,
        Err(err) => {
            return (
                Skin::default(),
                Some(SkinLoadError::Malformed(err.to_string())),
            );
        }
    };
    let pet = match value.get("pet").and_then(|p| p.as_table()) {
        Some(pet) => pet,
        None => {
            return (
                Skin::default(),
                Some(SkinLoadError::Malformed("no [pet] table".to_string())),
            );
        }
    };
    let palette = pet
        .get("palette")
        .and_then(|p| p.as_str())
        .unwrap_or(DEFAULT_PALETTE);
    if !is_hex_colour(palette) {
        return (
            Skin::default(),
            Some(SkinLoadError::BadPalette(palette.to_string())),
        );
    }
    let accessory = pet
        .get("accessory")
        .and_then(|a| a.as_str())
        .and_then(parse_accessory);
    (
        Skin {
            palette: palette.to_string(),
            accessory,
        },
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn every_server_event_name_maps_to_its_table_state() {
        assert_eq!(PetState::from_event("text.delta"), Some(PetState::Thinking));
        assert_eq!(PetState::from_event("reasoning"), Some(PetState::Thinking));
        assert_eq!(PetState::from_event("tool.call"), Some(PetState::Tool));
        assert_eq!(
            PetState::from_event("tool.result"),
            Some(PetState::Thinking)
        );
        assert_eq!(
            PetState::from_event("approval.needed"),
            Some(PetState::Waiting)
        );
        assert_eq!(PetState::from_event("turn.done"), Some(PetState::Done));
        assert_eq!(PetState::from_event("error"), Some(PetState::Error));
        assert_eq!(PetState::from_event("usage"), None);
        assert_eq!(PetState::from_event("route"), None);
    }

    #[test]
    fn done_holds_for_the_full_window_then_falls_to_idle_on_tick() {
        let mut state = PetState::Done;
        let held_since = Instant::now();
        state.tick(held_since, held_since + Duration::from_millis(500));
        assert_eq!(state, PetState::Done);
        state.tick(held_since, held_since + DONE_HOLD);
        assert_eq!(state, PetState::Idle);
    }

    #[test]
    fn tick_never_moves_a_state_other_than_done() {
        let mut state = PetState::Waiting;
        let held_since = Instant::now();
        state.tick(held_since, held_since + Duration::from_secs(60));
        assert_eq!(state, PetState::Waiting);
    }

    #[test]
    fn a_decision_answered_returns_waiting_to_thinking() {
        let mut state = PetState::Waiting;
        state.on_decision();
        assert_eq!(state, PetState::Thinking);
    }

    // One test, not two: it sets and unsets the process wide
    // `OMNIX_REDUCED_MOTION` env var, and cargo runs a crate's tests on more
    // than one thread, so a second test reading `frame` could see reduced
    // motion mid run. Only this thread ever touches the var.
    #[test]
    fn frame_advances_at_eight_per_second_then_freezes_at_zero_under_reduced_motion() {
        let since = Instant::now();
        assert_eq!(frame(since, since, 4), 0);
        assert_eq!(frame(since + Duration::from_millis(125), since, 4), 1);
        assert_eq!(frame(since + Duration::from_millis(999), since, 4), 3);
        // 8 frames in one second wraps a four frame loop exactly twice.
        assert_eq!(frame(since + Duration::from_secs(1), since, 4), 0);

        // Setting a process env var is unsafe only because another thread
        // reading it concurrently would race; folding the reduced motion
        // check into this same test is what makes that read back well
        // defined, not an assumption about the rest of the suite.
        unsafe {
            std::env::set_var("OMNIX_REDUCED_MOTION", "1");
        }
        assert_eq!(frame(since + Duration::from_secs(1), since, 4), 0);
        unsafe {
            std::env::remove_var("OMNIX_REDUCED_MOTION");
        }
    }

    #[test]
    fn the_ascii_fallback_never_emits_a_non_ascii_byte() {
        for state in [
            PetState::Idle,
            PetState::Thinking,
            PetState::Tool,
            PetState::Waiting,
            PetState::Done,
            PetState::Error,
        ] {
            for frame_index in 0..4 {
                let g = glyph(state, frame_index, false);
                assert!(
                    g.is_ascii(),
                    "{g:?} for {state:?} frame {frame_index} is not ASCII"
                );
            }
        }
    }

    #[test]
    fn colour_follows_the_design_doc_mapping() {
        assert_eq!(colour(PetState::Idle), Tone::Ink3);
        assert_eq!(colour(PetState::Thinking), Tone::Ink);
        assert_eq!(colour(PetState::Tool), Tone::Ink);
        assert_eq!(colour(PetState::Waiting), Tone::Wait);
        assert_eq!(colour(PetState::Done), Tone::Ok);
        assert_eq!(colour(PetState::Error), Tone::Danger);
    }

    #[test]
    fn idle_and_thinking_get_no_bubble_so_the_pet_never_narrates_on_its_own() {
        assert_eq!(bubble(PetState::Idle), None);
        assert_eq!(bubble(PetState::Thinking), None);
    }

    #[test]
    fn every_other_state_gets_the_one_short_line_the_design_doc_names() {
        assert_eq!(bubble(PetState::Tool), Some("working"));
        assert_eq!(bubble(PetState::Waiting), Some("needs you"));
        assert_eq!(bubble(PetState::Done), Some("done"));
        assert_eq!(bubble(PetState::Error), Some("failed"));
    }

    #[test]
    fn pet_line_names_the_state_and_leaves_off_a_bubble_it_has_none_of() {
        assert_eq!(pet_line(PetState::Idle, 0, true), "\u{00b7} idle");
    }

    #[test]
    fn pet_line_appends_the_bubble_when_the_state_has_one() {
        assert_eq!(pet_line(PetState::Error, 0, true), "\u{2717} error failed");
        assert_eq!(pet_line(PetState::Waiting, 0, false), "! waiting needs you");
    }

    #[test]
    fn a_missing_skin_file_loads_the_default_with_a_reason() {
        let home = tempfile_dir();
        let (skin, reason) = load(&home);
        assert_eq!(skin, Skin::default());
        assert_eq!(reason, Some(SkinLoadError::Missing));
    }

    #[test]
    fn a_well_formed_skin_file_parses_its_palette_and_accessory() {
        let home = tempfile_dir();
        std::fs::create_dir_all(home.join(".omnix")).unwrap();
        std::fs::write(
            home.join(".omnix").join("pet.toml"),
            "[pet]\npalette = \"#112233\"\naccessory = \"scarf\"\n",
        )
        .unwrap();
        let (skin, reason) = load(&home);
        assert_eq!(reason, None);
        assert_eq!(skin.palette, "#112233");
        assert_eq!(skin.accessory, Some(Accessory::Scarf));
    }

    #[test]
    fn garbage_toml_falls_back_to_the_default_skin() {
        let home = tempfile_dir();
        std::fs::create_dir_all(home.join(".omnix")).unwrap();
        std::fs::write(home.join(".omnix").join("pet.toml"), "not valid toml {{{").unwrap();
        let (skin, reason) = load(&home);
        assert_eq!(skin, Skin::default());
        assert!(matches!(reason, Some(SkinLoadError::Malformed(_))));
    }

    #[test]
    fn a_palette_that_is_not_a_hex_colour_is_rejected() {
        let home = tempfile_dir();
        std::fs::create_dir_all(home.join(".omnix")).unwrap();
        std::fs::write(
            home.join(".omnix").join("pet.toml"),
            "[pet]\npalette = \"amber\"\n",
        )
        .unwrap();
        let (skin, reason) = load(&home);
        assert_eq!(skin, Skin::default());
        assert!(matches!(reason, Some(SkinLoadError::BadPalette(_))));
    }

    fn tempfile_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "omnix-mascot-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}

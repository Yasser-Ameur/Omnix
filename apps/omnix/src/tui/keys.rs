//! Maps a crossterm key event onto what the client does with it. Kept apart
//! from `app` so the mapping is testable with no terminal and no app state
//! beyond "is the approval overlay open right now".

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    InsertChar(char),
    Backspace,
    Submit,
    Newline,
    Abort,
    ApprovalKey(char),
    /// `[dictation] key` (default `F5`), 4.13: toggles capture on and
    /// transcription off, the terminal's stand in for "hold" until a
    /// keyboard enhancement protocol's release events can be relied on.
    Dictate,
    /// Up: recalls the previous line of input history, or moves the slash
    /// popup's selection up when it is open (`app.rs` decides which, since
    /// only it knows whether the popup is showing).
    Up,
    /// Down: the Up's mirror image.
    Down,
    /// Ctrl+Up and Ctrl+Down: every session's
    /// prompt history rather than this session's.
    UpAll,
    DownAll,
    /// Ctrl+S: stash the draft, or bring the stash back.
    Stash,
    /// Tab: completes the slash popup's highlighted command into the
    /// buffer; does nothing when the popup is not open.
    Tab,
    /// Ctrl+C: Claude Code's progressive interrupt, as its documented key
    /// bindings describe it. `app.rs` reads the run state and input to
    /// decide abort, clear, or quit.
    CtrlC,
    /// Ctrl+O: expands an already unfolded tool result past its preview,
    /// Claude Code's "toggle transcript / expand collapsed tool lines".
    ExpandFully,
    /// `?` on an empty input line: opens the shortcut table.
    Shortcuts,
    None,
}

/// While the approval overlay is open, every key is either `a`, `d`, `s` or
/// nothing: the overlay blocks other input (4.11). `dictation_key` is
/// `[dictation] key` parsed once at startup (`app::parse_dictation_key`); it
/// is checked before the ordinary character mapping so a function key never
/// falls through to `Action::None`. `input_empty` is only consulted for `?`,
/// which opens the shortcut table on an empty line and types a literal `?`
/// otherwise, matching Claude Code's own `?`-toggle rule.
pub fn map_key(
    key: KeyEvent,
    approval_open: bool,
    dictation_key: KeyCode,
    input_empty: bool,
) -> Action {
    if approval_open {
        // The numbered options (`1` to `3`) are aliases for the same
        // letters the wire decision already used; `Enter` confirms the
        // default option (allow) and `Esc` cancels (deny), so the
        // "Press enter to confirm or esc to cancel" line the card prints
        // is a working key binding.
        return match key.code {
            KeyCode::Char(c @ ('a' | 'd' | 's')) => Action::ApprovalKey(c),
            KeyCode::Char('1') => Action::ApprovalKey('a'),
            KeyCode::Char('2') => Action::ApprovalKey('d'),
            KeyCode::Char('3') => Action::ApprovalKey('s'),
            KeyCode::Enter => Action::ApprovalKey('a'),
            KeyCode::Esc => Action::ApprovalKey('d'),
            _ => Action::None,
        };
    }

    if key.code == dictation_key {
        return Action::Dictate;
    }

    match key.code {
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => Action::Newline,
        KeyCode::Enter => Action::Submit,
        KeyCode::Backspace => Action::Backspace,
        KeyCode::Esc => Action::Abort,
        KeyCode::Up if key.modifiers.contains(KeyModifiers::CONTROL) => Action::UpAll,
        KeyCode::Down if key.modifiers.contains(KeyModifiers::CONTROL) => Action::DownAll,
        KeyCode::Up => Action::Up,
        KeyCode::Down => Action::Down,
        KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => Action::Stash,
        KeyCode::Tab => Action::Tab,
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => Action::CtrlC,
        KeyCode::Char('o') if key.modifiers.contains(KeyModifiers::CONTROL) => Action::ExpandFully,
        KeyCode::Char('?') if input_empty => Action::Shortcuts,
        KeyCode::Char(c) => Action::InsertChar(c),
        _ => Action::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEventKind;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        }
    }

    #[test]
    fn a_plain_enter_submits_and_shift_enter_inserts_a_newline() {
        assert_eq!(
            map_key(
                key(KeyCode::Enter, KeyModifiers::NONE),
                false,
                KeyCode::F(5),
                true
            ),
            Action::Submit
        );
        assert_eq!(
            map_key(
                key(KeyCode::Enter, KeyModifiers::SHIFT),
                false,
                KeyCode::F(5),
                true
            ),
            Action::Newline
        );
    }

    #[test]
    fn esc_always_maps_to_abort_leaving_the_double_press_timing_to_app() {
        assert_eq!(
            map_key(
                key(KeyCode::Esc, KeyModifiers::NONE),
                false,
                KeyCode::F(5),
                true
            ),
            Action::Abort
        );
    }

    #[test]
    fn while_an_approval_is_open_the_letters_numbers_enter_and_esc_all_decide_it() {
        assert_eq!(
            map_key(
                key(KeyCode::Char('a'), KeyModifiers::NONE),
                true,
                KeyCode::F(5),
                true
            ),
            Action::ApprovalKey('a')
        );
        assert_eq!(
            map_key(
                key(KeyCode::Char('d'), KeyModifiers::NONE),
                true,
                KeyCode::F(5),
                true
            ),
            Action::ApprovalKey('d')
        );
        assert_eq!(
            map_key(
                key(KeyCode::Char('s'), KeyModifiers::NONE),
                true,
                KeyCode::F(5),
                true
            ),
            Action::ApprovalKey('s')
        );
        assert_eq!(
            map_key(
                key(KeyCode::Char('1'), KeyModifiers::NONE),
                true,
                KeyCode::F(5),
                true
            ),
            Action::ApprovalKey('a')
        );
        assert_eq!(
            map_key(
                key(KeyCode::Char('2'), KeyModifiers::NONE),
                true,
                KeyCode::F(5),
                true
            ),
            Action::ApprovalKey('d')
        );
        assert_eq!(
            map_key(
                key(KeyCode::Char('3'), KeyModifiers::NONE),
                true,
                KeyCode::F(5),
                true
            ),
            Action::ApprovalKey('s')
        );
        assert_eq!(
            map_key(
                key(KeyCode::Enter, KeyModifiers::NONE),
                true,
                KeyCode::F(5),
                true
            ),
            Action::ApprovalKey('a'),
            "enter confirms the default option the approval's hint line names"
        );
        assert_eq!(
            map_key(
                key(KeyCode::Esc, KeyModifiers::NONE),
                true,
                KeyCode::F(5),
                true
            ),
            Action::ApprovalKey('d'),
            "esc cancels"
        );
        assert_eq!(
            map_key(
                key(KeyCode::Char('x'), KeyModifiers::NONE),
                true,
                KeyCode::F(5),
                true
            ),
            Action::None
        );
    }

    #[test]
    fn a_plain_character_inserts_when_no_approval_is_open() {
        assert_eq!(
            map_key(
                key(KeyCode::Char('h'), KeyModifiers::NONE),
                false,
                KeyCode::F(5),
                true
            ),
            Action::InsertChar('h')
        );
    }

    #[test]
    fn the_configured_dictation_key_dictates_before_the_ordinary_mapping_runs() {
        assert_eq!(
            map_key(
                key(KeyCode::F(5), KeyModifiers::NONE),
                false,
                KeyCode::F(5),
                true
            ),
            Action::Dictate
        );
        // A different configured key changes which key dictates.
        assert_eq!(
            map_key(
                key(KeyCode::F(9), KeyModifiers::NONE),
                false,
                KeyCode::F(9),
                true
            ),
            Action::Dictate
        );
        assert_eq!(
            map_key(
                key(KeyCode::F(9), KeyModifiers::NONE),
                false,
                KeyCode::F(5),
                true
            ),
            Action::None
        );
    }

    #[test]
    fn the_dictation_key_never_fires_while_an_approval_is_open() {
        assert_eq!(
            map_key(
                key(KeyCode::F(5), KeyModifiers::NONE),
                true,
                KeyCode::F(5),
                true
            ),
            Action::None
        );
    }

    #[test]
    fn up_and_down_recall_history_and_tab_completes_a_command() {
        assert_eq!(
            map_key(
                key(KeyCode::Up, KeyModifiers::NONE),
                false,
                KeyCode::F(5),
                true
            ),
            Action::Up
        );
        assert_eq!(
            map_key(
                key(KeyCode::Down, KeyModifiers::NONE),
                false,
                KeyCode::F(5),
                true
            ),
            Action::Down
        );
        assert_eq!(
            map_key(
                key(KeyCode::Tab, KeyModifiers::NONE),
                false,
                KeyCode::F(5),
                true
            ),
            Action::Tab
        );
    }

    #[test]
    fn ctrl_c_and_ctrl_o_map_to_their_own_actions_leaving_the_meaning_to_app() {
        assert_eq!(
            map_key(
                key(KeyCode::Char('c'), KeyModifiers::CONTROL),
                false,
                KeyCode::F(5),
                true
            ),
            Action::CtrlC
        );
        assert_eq!(
            map_key(
                key(KeyCode::Char('o'), KeyModifiers::CONTROL),
                false,
                KeyCode::F(5),
                true
            ),
            Action::ExpandFully
        );
    }

    #[test]
    fn ctrl_up_down_walk_every_session_and_ctrl_s_stashes() {
        let ctrl = |code| map_key(key(code, KeyModifiers::CONTROL), false, KeyCode::F(5), true);
        assert_eq!(ctrl(KeyCode::Up), Action::UpAll);
        assert_eq!(ctrl(KeyCode::Down), Action::DownAll);
        assert_eq!(ctrl(KeyCode::Char('s')), Action::Stash);
    }

    #[test]
    fn a_question_mark_opens_shortcuts_only_on_an_empty_line() {
        assert_eq!(
            map_key(
                key(KeyCode::Char('?'), KeyModifiers::NONE),
                false,
                KeyCode::F(5),
                true
            ),
            Action::Shortcuts
        );
        assert_eq!(
            map_key(
                key(KeyCode::Char('?'), KeyModifiers::NONE),
                false,
                KeyCode::F(5),
                false
            ),
            Action::InsertChar('?')
        );
    }
}

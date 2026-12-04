//! The one line input at the bottom, with a multi line mode Shift+Enter
//! turns on (4.11), Up and Down over the prompt history `history.rs` keeps
//! (this session's lines, or every session's with
//! Ctrl), and a one draft stash on Ctrl+S, OpenCode's `prompt/stash.tsx`
//! idea held in memory.

/// The composer's placeholder text, shown only while the buffer is empty
/// and no turn is in flight; `app.rs` decides when to draw it, this module
/// only carries the string so it lives in one place.
pub const PLACEHOLDER: &str =
    "Ask omnix to do something, @ for files, ! for a command, / for commands";

/// The placeholder while a turn runs (the
/// desktop's composer): what Enter and Tab do then.
pub const PLACEHOLDER_RUNNING: &str = "Enter to steer, Tab to queue";

/// Which history Up and Down walk: this session's lines, or every
/// session's (Ctrl+Up, Ctrl+Down).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Session,
    All,
}

/// What Ctrl+S did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stash {
    /// The draft went to the stash and the composer is empty.
    Stashed,
    /// The stash came back; anything typed since took its place.
    Restored,
    /// Nothing typed and nothing stashed.
    Nothing,
}

#[derive(Debug, Default)]
pub struct InputBox {
    buffer: String,
    multiline: bool,
    /// Where Up/Down sit: `None` while editing the live buffer, `Some((scope,
    /// i))` while the `i`th entry (oldest first) of that scope's list shows.
    /// Down past the newest entry returns to `None` and restores whatever
    /// was being typed before Up was first pressed.
    cursor: Option<(Scope, usize)>,
    /// The buffer's content the moment Up was first pressed, restored when
    /// Down walks back past the newest history entry.
    draft: String,
    /// Ctrl+S's stashed draft.
    stash: Option<String>,
}

impl InputBox {
    pub fn new() -> Self {
        InputBox::default()
    }

    pub fn text(&self) -> &str {
        &self.buffer
    }

    /// The line being typed right now: the whole buffer in single line
    /// mode, or whatever sits after the last newline in multi line mode.
    /// Both the composer's own render and the slash popup's filter read
    /// this instead of duplicating the split.
    pub fn current_line(&self) -> &str {
        self.buffer.rsplit('\n').next().unwrap_or_default()
    }

    pub fn is_multiline(&self) -> bool {
        self.multiline
    }

    pub fn has_stash(&self) -> bool {
        self.stash.is_some()
    }

    pub fn insert(&mut self, c: char) {
        self.cursor = None;
        self.buffer.push(c);
    }

    pub fn backspace(&mut self) {
        self.cursor = None;
        self.buffer.pop();
    }

    /// Replaces the whole buffer, for a completion or a message put back.
    /// A line break in `text` turns multi line mode on, so a handed back
    /// queue shows as the lines it is.
    pub fn replace(&mut self, text: &str) {
        self.cursor = None;
        self.multiline = text.contains('\n');
        self.buffer = text.to_string();
    }

    /// Shift+Enter: a newline in the buffer and multi line mode from then on,
    /// so the input area grows instead of submitting.
    pub fn newline(&mut self) {
        self.cursor = None;
        self.buffer.push('\n');
        self.multiline = true;
    }

    /// Drains the buffer for sending and drops back to single line mode;
    /// recording what was sent is the caller's (`history.rs`).
    pub fn take(&mut self) -> String {
        self.multiline = false;
        self.cursor = None;
        std::mem::take(&mut self.buffer)
    }

    /// Ctrl+C's "clear" step (Claude Code's documented key bindings): empties
    /// the buffer without recording it as a sent line, since nothing was
    /// actually sent.
    pub fn clear(&mut self) {
        self.cursor = None;
        self.multiline = false;
        self.buffer.clear();
    }

    /// Up over `entries` (oldest first): one entry further back, the live
    /// buffer kept the first time so Down can restore it; switching scope
    /// starts again from that scope's newest entry. Does nothing with no
    /// entries.
    pub fn history_prev(&mut self, scope: Scope, entries: &[String]) {
        if entries.is_empty() {
            return;
        }
        let next = match self.cursor {
            None => {
                self.draft = self.buffer.clone();
                entries.len() - 1
            }
            Some((s, _)) if s != scope => entries.len() - 1,
            Some((_, i)) => i.saturating_sub(1).min(entries.len() - 1),
        };
        self.cursor = Some((scope, next));
        self.buffer = entries[next].clone();
        self.multiline = self.buffer.contains('\n');
    }

    /// Down: one entry forward, or back to the kept draft once past the
    /// newest. Does nothing while not browsing.
    pub fn history_next(&mut self, scope: Scope, entries: &[String]) {
        let Some((s, index)) = self.cursor else {
            return;
        };
        if s != scope || index + 1 >= entries.len() {
            self.cursor = None;
            self.buffer = std::mem::take(&mut self.draft);
        } else {
            self.cursor = Some((scope, index + 1));
            self.buffer = entries[index + 1].clone();
        }
        self.multiline = self.buffer.contains('\n');
    }

    /// Ctrl+S: an empty stash takes the draft, a full one comes back and
    /// takes whatever was typed since in its place.
    pub fn toggle_stash(&mut self) -> Stash {
        match self.stash.take() {
            Some(stashed) => {
                let typed = std::mem::take(&mut self.buffer);
                self.stash = (!typed.is_empty()).then_some(typed);
                self.replace(&stashed);
                Stash::Restored
            }
            None if self.buffer.is_empty() => Stash::Nothing,
            None => {
                self.stash = Some(self.take());
                Stash::Stashed
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn typed_characters_build_up_the_buffer_in_order() {
        let mut input = InputBox::new();
        input.insert('h');
        input.insert('i');
        assert_eq!(input.text(), "hi");
    }

    #[test]
    fn backspace_removes_the_last_character_only() {
        let mut input = InputBox::new();
        input.insert('h');
        input.insert('i');
        input.backspace();
        assert_eq!(input.text(), "h");
    }

    #[test]
    fn shift_enter_arms_multiline_mode_and_a_plain_enter_never_does() {
        let mut input = InputBox::new();
        assert!(!input.is_multiline());
        input.newline();
        assert!(input.is_multiline());
        assert_eq!(input.text(), "\n");
    }

    #[test]
    fn taking_the_buffer_empties_it_and_drops_multiline_mode() {
        let mut input = InputBox::new();
        input.insert('x');
        input.newline();
        let sent = input.take();
        assert_eq!(sent, "x\n");
        assert_eq!(input.text(), "");
        assert!(!input.is_multiline());
    }

    #[test]
    fn up_walks_the_entries_newest_first_and_down_restores_the_draft() {
        let mut input = InputBox::new();
        let entries = lines(&["a", "b"]);
        input.insert('d');
        input.history_prev(Scope::Session, &entries);
        assert_eq!(input.text(), "b");
        input.history_prev(Scope::Session, &entries);
        assert_eq!(input.text(), "a");
        // Past the oldest entry, Up stays put.
        input.history_prev(Scope::Session, &entries);
        assert_eq!(input.text(), "a");
        input.history_next(Scope::Session, &entries);
        assert_eq!(input.text(), "b");
        input.history_next(Scope::Session, &entries);
        assert_eq!(input.text(), "d");
    }

    /// Ctrl+Up while walking this session's lines starts again from the
    /// newest line of every session, the draft kept.
    #[test]
    fn switching_scope_starts_from_the_other_lists_newest_entry() {
        let mut input = InputBox::new();
        input.insert('d');
        input.history_prev(Scope::Session, &lines(&["mine"]));
        assert_eq!(input.text(), "mine");
        let all = lines(&["mine", "other session"]);
        input.history_prev(Scope::All, &all);
        assert_eq!(input.text(), "other session");
        input.history_prev(Scope::All, &all);
        assert_eq!(input.text(), "mine");
        input.history_next(Scope::Session, &lines(&["mine"]));
        assert_eq!(input.text(), "d");
    }

    #[test]
    fn typing_after_recalling_history_stops_browsing_it() {
        let mut input = InputBox::new();
        let entries = lines(&["a", "b"]);
        input.history_prev(Scope::Session, &entries);
        input.insert('!');
        assert_eq!(input.text(), "b!");
        // Up now starts a fresh walk from the top again, not from "b!".
        input.history_prev(Scope::Session, &entries);
        assert_eq!(input.text(), "b");
    }

    #[test]
    fn history_keys_on_an_empty_history_do_nothing() {
        let mut input = InputBox::new();
        input.insert('x');
        input.history_prev(Scope::Session, &[]);
        assert_eq!(input.text(), "x");
        input.history_next(Scope::Session, &[]);
        assert_eq!(input.text(), "x");
    }

    /// Ctrl+S stashes the draft, the next Ctrl+S restores it, and anything
    /// typed in between takes the stash's place.
    #[test]
    fn ctrl_s_stashes_the_draft_and_the_next_one_restores_it() {
        let mut input = InputBox::new();
        assert_eq!(input.toggle_stash(), Stash::Nothing);
        for c in "half a thought".chars() {
            input.insert(c);
        }
        assert_eq!(input.toggle_stash(), Stash::Stashed);
        assert_eq!(input.text(), "");
        assert!(input.has_stash());
        input.insert('q');
        assert_eq!(input.toggle_stash(), Stash::Restored);
        assert_eq!(input.text(), "half a thought");
        assert_eq!(input.toggle_stash(), Stash::Restored);
        assert_eq!(input.text(), "q");
        // Restoring with nothing typed empties the stash.
        input.clear();
        assert_eq!(input.toggle_stash(), Stash::Restored);
        assert_eq!(input.text(), "half a thought");
        assert!(!input.has_stash());
    }
}

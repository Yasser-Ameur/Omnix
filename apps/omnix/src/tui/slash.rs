//! The `/` popup: a two column list of every command, filtered by
//! whatever has been typed after the slash, Up and Down moving the
//! selection, Tab or Enter accepting it, Esc closing it. The list itself is
//! `app.rs`'s commands (`slash_command`) plus `/quit`, so quitting is
//! listed beside its key (Ctrl+C on an empty composer), and `/sessions`
//! (`docs/omnix.md` 4.11), which lists the ids `/resume <id>` takes.
pub const COMMANDS: &[(&str, &str)] = &[
    (
        "model",
        "list the models, or /model <name> [effort] for this session",
    ),
    ("route", "show the model the last turn routed to"),
    ("resume", "resume a session by id"),
    (
        "sessions",
        "list the ten most recent sessions, or `archived`",
    ),
    ("search", "find words in every session, Enter opens a hit"),
    ("archive", "archive this session, out of the list"),
    ("unarchive", "bring this session back to the list"),
    ("pin", "pin this session first in /sessions"),
    ("unpin", "unpin this session"),
    (
        "usage",
        "this session's usage by model, skill, agent and server",
    ),
    ("continue", "try now instead of waiting for a usage limit"),
    ("fork", "fork this session, or before your nth last message"),
    ("status", "show the session, its route and its sandbox"),
    ("mcp", "list the MCP servers, their state and tools"),
    (
        "mode",
        "the next turn's mode: ask, auto, edits, plan, bypass",
    ),
    (
        "sandbox",
        "switch the sandbox: read-only, workspace-write, unconfined",
    ),
    ("compact", "compact the transcript now"),
    ("undo", "undo the files the last turn changed"),
    ("redo", "put back the files the last undo restored"),
    (
        "rewind",
        "go back to a turn: the conversation, the code or both",
    ),
    (
        "copy",
        "copy the last reply, or /copy <n> the nth from the end",
    ),
    ("history", "pick a past prompt, most used first"),
    ("slot", "ten saved prompts: /slot [n] [set <text>|clear]"),
    ("effort", "the next turn's effort: /effort <level>"),
    ("permissions", "the next turn's mode: /permissions <mode>"),
    (
        "preset",
        "pick a saved model and effort, /preset <name> or off",
    ),
    ("notify", "terminal notifications: /notify on or off"),
    ("new", "a new session here, --worktree for its own worktree"),
    (
        "apply",
        "apply a worktree session, a compared run or a child",
    ),
    ("goal", "set, show or stop the session's goal"),
    ("loop", "run a prompt on an interval, list or stop loops"),
    (
        "best-of",
        "run the last message n ways in worktrees and compare",
    ),
    ("voice", "arm or disarm dictation"),
    ("pet", "show the mascot's current state"),
    ("help", "list every slash command"),
    ("quit", "exit the client"),
];

/// The popup's own state: whether it is open and which row is highlighted.
/// `app.rs` derives openness from the input box's text (starting with `/`
/// and no space yet) rather than storing a separate flag, so this only
/// tracks what a flat derivation cannot: the selection.
#[derive(Debug, Default)]
pub struct SlashPopup {
    pub selected: usize,
}

impl SlashPopup {
    pub fn new() -> Self {
        SlashPopup::default()
    }

    /// Every command whose name starts with `query` (case insensitive, the
    /// text after `/` and before any space), in list order, an exact match
    /// first.
    pub fn filtered(query: &str) -> Vec<(&'static str, &'static str)> {
        let query = query.to_ascii_lowercase();
        // A name typed whole comes first, so `/mode` Enter is `/mode`,
        // never the `/model` it prefixes.
        let mut rows: Vec<_> = COMMANDS
            .iter()
            .filter(|(name, _)| name.starts_with(&query))
            .copied()
            .collect();
        rows.sort_by_key(|(name, _)| *name != query);
        rows
    }

    /// Moves the selection down, wrapping, clamped to how many rows the
    /// current filter has.
    pub fn move_down(&mut self, row_count: usize) {
        if row_count == 0 {
            self.selected = 0;
            return;
        }
        self.selected = (self.selected + 1) % row_count;
    }

    /// Moves the selection up, wrapping.
    pub fn move_up(&mut self, row_count: usize) {
        if row_count == 0 {
            self.selected = 0;
            return;
        }
        self.selected = (self.selected + row_count - 1) % row_count;
    }

    /// Resets the selection to the top row; called whenever the filter text
    /// changes, so a stale index never points past a shorter list.
    pub fn reset(&mut self) {
        self.selected = 0;
    }

    /// The name at the current selection within `rows`, clamped so a filter
    /// change that shrank the list never panics.
    #[cfg(test)]
    pub fn selected_name<'a>(&self, rows: &[(&'a str, &'a str)]) -> Option<&'a str> {
        rows.get(self.selected.min(rows.len().saturating_sub(1)))
            .map(|(name, _)| *name)
    }
}

/// Whether the input text (whatever is on the current line) should open the
/// popup: starts with `/`, and no space yet, i.e. still typing the command
/// name rather than its argument.
pub fn should_show(current_line: &str) -> bool {
    current_line.starts_with('/') && !current_line.contains(' ')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_query_after_the_slash_lists_every_command() {
        assert_eq!(SlashPopup::filtered("").len(), COMMANDS.len());
    }

    #[test]
    fn typing_narrows_the_list_to_matching_prefixes() {
        let rows = SlashPopup::filtered("ro");
        assert_eq!(
            rows,
            vec![("route", "show the model the last turn routed to")]
        );
    }

    #[test]
    fn should_show_is_true_only_while_still_typing_the_command_name() {
        assert!(should_show("/"));
        assert!(should_show("/mod"));
        assert!(!should_show("/model arg"));
        assert!(!should_show("hello"));
        assert!(!should_show(""));
    }

    #[test]
    fn moving_the_selection_wraps_both_directions() {
        let mut popup = SlashPopup::new();
        popup.move_up(3);
        assert_eq!(popup.selected, 2);
        popup.move_down(3);
        assert_eq!(popup.selected, 0);
    }

    #[test]
    fn selected_name_reads_out_of_the_current_filtered_rows() {
        let mut popup = SlashPopup::new();
        let rows = SlashPopup::filtered("");
        popup.selected = 2;
        assert_eq!(popup.selected_name(&rows), Some("resume"));
    }
}

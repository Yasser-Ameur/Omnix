//! The parked call overlay (4.11): `approval.needed` opens it in the middle
//! of the screen with the tool name and arguments, and it blocks input until
//! answered with `a`, `d` or `s`.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub struct PendingApproval {
    pub approval_id: String,
    pub tool_call_id: String,
    pub name: String,
    pub input: Value,
    /// A child agent's own approval: the child's
    /// session, answered through its own decisions route, and the name the
    /// overlay gives it.
    pub child: Option<ChildRef>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChildRef {
    pub id: String,
    pub name: String,
}

/// The desktop card's question for a call (`approval.js`'s
/// `questionTitle`): an edit asks `Make these edits?`, a command `Run this
/// command?`, a spawn `Allow <type>(<description>)?`, anything else `Allow
/// <tool>?`.
pub fn question(name: &str, input: &Value) -> String {
    let bare = name.strip_prefix("mcp__omnix__").unwrap_or(name);
    match bare {
        "guard" => "Go on?".to_string(),
        "apply_patch" | "Edit" | "Write" => "Make these edits?".to_string(),
        "Bash" | "PowerShell" | "run_command" | "command_execution" => {
            "Run this command?".to_string()
        }
        _ => match crate::tui::transcript::spawn_heading(name, input) {
            Some(heading) => format!("Allow {heading}?"),
            None => format!("Allow {name}?"),
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny,
    AllowSession,
}

impl Decision {
    /// `allow` and `remember`, the two fields `POST /decisions` needs
    /// besides the turn and tool call id (`docs/omnix.md` 4.10).
    pub fn wire_fields(self) -> (bool, bool) {
        match self {
            Decision::Allow => (true, false),
            Decision::Deny => (false, false),
            Decision::AllowSession => (true, true),
        }
    }
}

/// A call's input in words for the overlay's reason line, never its JSON
/// (a person reads words, not JSON): each string field, an array of strings joined by
/// spaces (a command's argv), the rest left out.
pub fn readable(input: &Value) -> String {
    let parts: Vec<String> = input
        .as_object()
        .into_iter()
        .flat_map(|map| map.values())
        .filter_map(|v| match v {
            Value::String(s) => Some(first_line(s)),
            Value::Array(items) if items.iter().all(Value::is_string) && !items.is_empty() => Some(
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        "no arguments".to_string()
    } else {
        parts.join(", ")
    }
}

/// A string's first line, `…` after it when more followed.
fn first_line(text: &str) -> String {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or_default().to_string();
    if lines.next().is_some() {
        format!("{first} \u{2026}")
    } else {
        first
    }
}

/// What the call does, in words, under the overlay's question: a patch's
/// files in Codex's verbs (`Added notes.txt +3 -0`), a delegated edit's
/// file, else the input in words (`readable`).
pub fn detail(name: &str, input: &Value) -> String {
    let bare = name.strip_prefix("mcp__omnix__").unwrap_or(name);
    match bare {
        "apply_patch" => {
            let rows =
                crate::tui::wording::patch_rows(input["patch"].as_str().unwrap_or_default(), None);
            if rows.is_empty() {
                readable(input)
            } else {
                rows.iter()
                    .map(|r| r.title())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        "Edit" | "Write" => crate::tui::wording::target_path(input)
            .map(str::to_string)
            .unwrap_or_else(|| readable(input)),
        _ => readable(input),
    }
}

/// A tiny state machine: either nothing is parked, or exactly one call is,
/// and the overlay is showing it.
#[derive(Debug, Default)]
pub enum ApprovalState {
    #[default]
    None,
    Open(PendingApproval),
}

impl ApprovalState {
    pub fn is_open(&self) -> bool {
        matches!(self, ApprovalState::Open(_))
    }

    pub fn open(&mut self, approval: PendingApproval) {
        *self = ApprovalState::Open(approval);
    }

    /// `'a'`, `'d'` or `'s'` while the overlay is open resolves it and
    /// returns the approval plus what was decided; any other key, or no
    /// overlay open, changes nothing.
    pub fn decide(&mut self, key: char) -> Option<(PendingApproval, Decision)> {
        let decision = match key {
            'a' => Decision::Allow,
            'd' => Decision::Deny,
            's' => Decision::AllowSession,
            _ => return None,
        };
        match std::mem::take(self) {
            ApprovalState::Open(approval) => Some((approval, decision)),
            ApprovalState::None => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> PendingApproval {
        PendingApproval {
            approval_id: "ap1".into(),
            tool_call_id: "tc1".into(),
            name: "apply_patch".into(),
            input: serde_json::json!({"path": "a.rs"}),
            child: None,
        }
    }

    #[test]
    fn the_reason_names_the_input_in_words_never_json() {
        let input = serde_json::json!({"command": ["git", "push"], "timeout": 5, "cwd": "src"});
        assert_eq!(readable(&input), "git push, src");
        assert_eq!(readable(&serde_json::json!({"n": 1})), "no arguments");
    }

    #[test]
    fn a_patchs_detail_names_its_files_and_a_long_string_its_first_line() {
        let patch =
            serde_json::json!({"patch": "*** Begin Patch\n*** Add File: x\n+y\n*** End Patch"});
        assert_eq!(detail("apply_patch", &patch), "Added x +1 -0");
        assert_eq!(
            detail(
                "Write",
                &serde_json::json!({"file_path": "a.md", "content": "x"})
            ),
            "a.md"
        );
        assert_eq!(
            readable(&serde_json::json!({"cmd": "one\ntwo"})),
            "one \u{2026}"
        );
    }

    #[test]
    fn the_question_is_the_desktop_cards() {
        let q = |name: &str, input: Value| question(name, &input);
        assert_eq!(q("apply_patch", Value::Null), "Make these edits?");
        assert_eq!(
            q("mcp__omnix__run_command", Value::Null),
            "Run this command?"
        );
        assert_eq!(q("Bash", Value::Null), "Run this command?");
        assert_eq!(
            q(
                "spawn_agent",
                serde_json::json!({"subagent_type": "reviewer", "description": "Review"})
            ),
            "Allow reviewer(Review)?"
        );
        assert_eq!(q("WebFetch", Value::Null), "Allow WebFetch?");
    }

    #[test]
    fn opening_an_approval_blocks_until_a_recognised_key_decides_it() {
        let mut state = ApprovalState::default();
        assert!(!state.is_open());
        state.open(sample());
        assert!(state.is_open());
        assert!(
            state.decide('x').is_none(),
            "an unrelated key leaves it open"
        );
        assert!(state.is_open());
        let (approval, decision) = state.decide('a').unwrap();
        assert_eq!(approval, sample());
        assert_eq!(decision, Decision::Allow);
        assert!(!state.is_open());
    }

    #[test]
    fn deny_and_allow_for_session_map_to_the_wire_fields_the_server_expects() {
        assert_eq!(Decision::Allow.wire_fields(), (true, false));
        assert_eq!(Decision::Deny.wire_fields(), (false, false));
        assert_eq!(Decision::AllowSession.wire_fields(), (true, true));
    }

    #[test]
    fn deciding_with_nothing_open_does_nothing() {
        let mut state = ApprovalState::default();
        assert!(state.decide('a').is_none());
    }
}

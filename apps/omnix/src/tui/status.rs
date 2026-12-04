//! The status line: session id, model and provider from the last `route`
//! event, cost from `usage` events (the number the server sends, never
//! priced again here), and the mascot's own glyph and colour (4.11, 4.14);
//! and, while a turn is in flight, the working indicator's elapsed seconds
//! and token count (Codex's working
//! indicator).
//!
//! Everything here goes through `mascot::PetState::from_event`,
//! `mascot::glyph`, `mascot::colour` and `mascot::frame`, so the terminal
//! and the desktop tray read one state machine, not two.

use std::time::{Duration, Instant};

use omnix::mascot::{self, PetState};

use crate::tui::transcript::ServerEvent;

/// The name callers outside this file (the terminal's colour mapping) use
/// for the six states `mascot::PetState` defines.
pub type RunState = PetState;

/// The server event type string `mascot::PetState::from_event` expects, for
/// the `ServerEvent` this client already parsed it into
/// (`transcript::ServerEvent::parse` is the inverse of this mapping). `None`
/// for an event the pet does not react to (`Usage`, `Route`), the same
/// events `mascot::PetState::from_event` returns `None` for.
fn event_type(event: &ServerEvent) -> Option<&'static str> {
    match event {
        ServerEvent::TextDelta { .. } => Some("text.delta"),
        ServerEvent::Reasoning => Some("reasoning"),
        ServerEvent::ToolCall { .. } => Some("tool.call"),
        ServerEvent::ToolResult { .. } => Some("tool.result"),
        ServerEvent::ApprovalNeeded { .. } => Some("approval.needed"),
        ServerEvent::TurnDone { .. } => Some("turn.done"),
        ServerEvent::Error { .. } => Some("error"),
        ServerEvent::Usage { .. }
        | ServerEvent::Route { .. }
        | ServerEvent::Compaction { .. }
        | ServerEvent::Fork { .. }
        | ServerEvent::Notice { .. }
        | ServerEvent::Limit { .. }
        | ServerEvent::ToolDelta { .. }
        | ServerEvent::Reset
        | ServerEvent::CheckpointFiles { .. }
        | ServerEvent::Undone { .. }
        | ServerEvent::AutoDecision { .. }
        | ServerEvent::User { .. }
        | ServerEvent::Assistant { .. }
        | ServerEvent::Shell { .. }
        | ServerEvent::Decision { .. }
        | ServerEvent::Hook { .. } => None,
    }
}

/// How many frames the terminal's spinners cycle through
/// (`mascot::BRAILLE_SPINNER`/`ASCII_SPINNER` are both this long); the sheet
/// contract's 8 columns are the webview's own frame count, not the
/// terminal's.
const SPINNER_FRAMES: u32 = 4;

#[derive(Debug)]
pub struct Status {
    pub session_id: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub cost_usd: Option<f64>,
    pub state: RunState,
    /// When `state` last changed, so `mascot::frame` can animate the
    /// spinner and `mascot::tick` can hold `Done` for its window.
    pub state_since: Instant,
    /// When the turn now in flight started, so the working indicator can
    /// show live elapsed seconds. `None` whenever `state` is `Idle`, `Done`
    /// or `Error`.
    pub turn_started: Option<Instant>,
    /// The last token count a `usage` event carried, kept across the whole
    /// session the way `cost_usd` is; `None` until the server has sent one.
    pub tokens: Option<u64>,
}

impl Status {
    pub fn new() -> Self {
        let now = Instant::now();
        Status {
            session_id: None,
            provider: None,
            model: None,
            cost_usd: None,
            state: PetState::Idle,
            state_since: now,
            turn_started: None,
            tokens: None,
        }
    }

    /// Moves `state` to whatever `mascot::PetState::from_event` maps this
    /// event's type to, leaving it put for an event the pet does not react
    /// to (`Usage`, `Route`), exactly as `mascot.rs` defines the mapping.
    pub fn apply(&mut self, event: &ServerEvent) {
        let was_running = self.is_running();
        match event {
            ServerEvent::Route {
                provider, model, ..
            } => {
                self.provider = Some(provider.clone());
                self.model = Some(model.clone());
            }
            ServerEvent::Usage { cost_usd, tokens } => {
                if cost_usd.is_some() {
                    self.cost_usd = *cost_usd;
                }
                if tokens.is_some() {
                    self.tokens = *tokens;
                }
            }
            _ => {}
        }
        // A fork is idle, whatever the copy ended on (a parked approval, a
        // cut mid call), until its own first turn starts, and counts only
        // its own usage: the copied `usage` items were paid by the source.
        if let ServerEvent::Fork { .. } = event {
            self.set_state(PetState::Idle);
            self.cost_usd = None;
            self.tokens = None;
        }
        // A result a fork wrote starts no turn, and settles the fork back to
        // idle: it always follows the marker, and a background child's
        // settle pair puts its own `agent_done` call before it.
        let fork_closed = matches!(
            event,
            ServerEvent::ToolResult {
                forked: Some(_),
                ..
            }
        );
        // A turn's own `user` item (never a steer, which lands inside one)
        // starts it, so a message sent reads as running before the first
        // delta (Enter then steers, Tab queues).
        let started = matches!(event, ServerEvent::User { steer: false, .. });
        if fork_closed {
            self.set_state(PetState::Idle);
        } else if started {
            self.set_state(PetState::Thinking);
        } else if let Some(event_type) = event_type(event)
            && let Some(next) = PetState::from_event(event_type)
        {
            self.set_state(next);
        }
        if !was_running && self.is_running() {
            self.turn_started = Some(Instant::now());
        }
        if !self.is_running() {
            self.turn_started = None;
        }
    }

    /// A parked call answered: the pet returns to thinking, same as
    /// `mascot::PetState::on_decision`. Called from the approval overlay's
    /// own handler, not from a server event; the call site belongs in
    /// `app.rs`, outside this file, and nothing there calls it.
    #[allow(dead_code, reason = "public API for app.rs's approval handler")]
    pub fn on_decision(&mut self) {
        self.state.on_decision();
        self.state_since = Instant::now();
    }

    /// Applies `mascot::PetState::tick`'s done hold: `Done` falls back to
    /// `Idle` once `now` is past the hold window. Every other state is
    /// untouched. Callers redraw on an interval already (the working
    /// indicator's elapsed seconds need it); this rides the same clock.
    /// Wiring the periodic call is `app.rs`/`mod.rs`
    /// redraw loop, outside this file.
    #[allow(dead_code, reason = "public API for app.rs's redraw loop")]
    pub fn tick(&mut self, now: Instant) {
        let before = self.state;
        self.state.tick(self.state_since, now);
        if self.state != before {
            self.state_since = now;
        }
    }

    fn set_state(&mut self, next: PetState) {
        if next != self.state {
            self.state = next;
            self.state_since = Instant::now();
        }
    }

    /// A turn is in flight whenever the state is one the working indicator
    /// covers: thinking, running a tool, or parked on an approval.
    pub fn is_running(&self) -> bool {
        matches!(
            self.state,
            PetState::Thinking | PetState::Tool | PetState::Waiting
        )
    }

    /// Seconds elapsed since the current turn started, `Duration::ZERO`
    /// when none is in flight.
    pub fn elapsed(&self) -> Duration {
        self.turn_started
            .map(|start| start.elapsed())
            .unwrap_or_default()
    }

    /// The frame index the mascot's spinner is on right now, always 0 under
    /// reduced motion and for a state with no motion (`mascot::frame`).
    fn frame_index(&self) -> u32 {
        mascot::frame(Instant::now(), self.state_since, SPINNER_FRAMES)
    }

    /// The footer's words: the state glyph, the session, the route (`no
    /// route yet` in words before the first turn, never
    /// `?/?`) and the cost once a turn priced one.
    pub fn line(&self, unicode: bool) -> String {
        let route = match (&self.provider, &self.model) {
            (Some(provider), Some(model)) => format!("{provider}/{model}"),
            _ => crate::tui::app::NO_ROUTE.to_string(),
        };
        let mut out = format!(
            "{} {} {route}",
            mascot::glyph(self.state, self.frame_index(), unicode),
            self.session_id.as_deref().unwrap_or("no session"),
        );
        if let Some(cost) = self.cost_usd {
            out.push_str(&format!(" ${cost:.4}"));
        }
        out
    }
}

impl Default for Status {
    fn default() -> Self {
        Status::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_says_no_route_yet_in_words_and_the_cost_once_known() {
        let mut s = Status::new();
        s.session_id = Some("s1".into());
        assert!(
            s.line(true).ends_with(" s1 no route yet"),
            "{}",
            s.line(true)
        );
        s.apply(&ServerEvent::Route {
            provider: "anthropic".into(),
            model: "m".into(),
            effort: None,
        });
        s.apply(&ServerEvent::Usage {
            cost_usd: Some(0.5),
            tokens: None,
        });
        assert!(s.line(true).ends_with(" s1 anthropic/m $0.5000"));
    }

    #[test]
    fn a_route_event_sets_provider_and_model() {
        let mut s = Status::new();
        s.apply(&ServerEvent::Route {
            provider: "anthropic".into(),
            model: "claude-sonnet-5".into(),
            effort: None,
        });
        assert_eq!(s.provider.as_deref(), Some("anthropic"));
        assert_eq!(s.model.as_deref(), Some("claude-sonnet-5"));
    }

    #[test]
    fn cost_comes_from_the_server_and_is_never_recomputed_here() {
        let mut s = Status::new();
        s.apply(&ServerEvent::Usage {
            cost_usd: Some(0.0123),
            tokens: None,
        });
        assert_eq!(s.cost_usd, Some(0.0123));
    }

    #[test]
    fn a_turn_starting_records_when_it_started_and_finishing_clears_it() {
        let mut s = Status::new();
        assert!(s.turn_started.is_none());
        s.apply(&ServerEvent::TextDelta { text: "hi".into() });
        assert!(s.turn_started.is_some());
        assert!(s.is_running());
        s.apply(&ServerEvent::TurnDone { reason: None });
        assert!(s.turn_started.is_none());
        assert!(!s.is_running());
    }

    #[test]
    fn the_state_walks_idle_thinking_tool_waiting_done_error() {
        let mut s = Status::new();
        assert_eq!(s.state, PetState::Idle);
        s.apply(&ServerEvent::TextDelta { text: "hi".into() });
        assert_eq!(s.state, PetState::Thinking);
        s.apply(&ServerEvent::ToolCall {
            id: String::new(),
            name: "grep".into(),
            input: serde_json::Value::Null,
        });
        assert_eq!(s.state, PetState::Tool);
        s.apply(&ServerEvent::ApprovalNeeded {
            approval_id: "a".into(),
            tool_call_id: "1".into(),
            name: "grep".into(),
            input: serde_json::Value::Null,
        });
        assert_eq!(s.state, PetState::Waiting);
        s.apply(&ServerEvent::TurnDone { reason: None });
        assert_eq!(s.state, PetState::Done);
        s.apply(&ServerEvent::Error {
            message: "boom".into(),
            fix: None,
        });
        assert_eq!(s.state, PetState::Error);
    }

    #[test]
    fn every_state_has_a_distinct_ascii_fallback() {
        use std::collections::HashSet;
        let states = [
            PetState::Idle,
            PetState::Thinking,
            PetState::Tool,
            PetState::Waiting,
            PetState::Done,
            PetState::Error,
        ];
        let ascii: HashSet<_> = states.iter().map(|s| mascot::glyph(*s, 0, false)).collect();
        assert_eq!(ascii.len(), states.len());
    }

    /// The status line carries no glyph table of its own. Every event this
    /// client parses must render exactly the glyph `mascot.rs` defines
    /// for the state that event maps to, at frame 0, and no other symbol.
    #[test]
    fn every_event_type_renders_the_glyph_mascot_defines_and_none_other() {
        let cases: &[(ServerEvent, PetState)] = &[
            (
                ServerEvent::TextDelta { text: "hi".into() },
                PetState::Thinking,
            ),
            (ServerEvent::Reasoning, PetState::Thinking),
            (
                ServerEvent::ToolCall {
                    id: String::new(),
                    name: "grep".into(),
                    input: serde_json::Value::Null,
                },
                PetState::Tool,
            ),
            (
                ServerEvent::ToolResult {
                    id: String::new(),
                    is_error: false,
                    content: String::new(),
                    forked: None,
                    closed: None,
                },
                PetState::Thinking,
            ),
            (
                ServerEvent::ApprovalNeeded {
                    approval_id: "a".into(),
                    tool_call_id: "1".into(),
                    name: "grep".into(),
                    input: serde_json::Value::Null,
                },
                PetState::Waiting,
            ),
            (ServerEvent::TurnDone { reason: None }, PetState::Done),
            (
                ServerEvent::Error {
                    message: "boom".into(),
                    fix: None,
                },
                PetState::Error,
            ),
        ];
        for (event, expected_state) in cases {
            let mut s = Status::new();
            s.apply(event);
            assert_eq!(s.state, *expected_state, "event {event:?}");
            let expected_glyph = mascot::glyph(*expected_state, 0, true);
            assert!(
                s.line(true).starts_with(expected_glyph),
                "event {event:?} rendered {:?}, mascot.rs defines {expected_glyph:?}",
                s.line(true)
            );
        }
    }

    /// A `Usage` or `Route` event carries no state of its own
    /// (`mascot::PetState::from_event` returns `None` for both), so it must
    /// never move the mascot off whatever it was already showing.
    #[test]
    fn usage_and_route_events_never_move_the_state() {
        let mut s = Status::new();
        s.apply(&ServerEvent::ToolCall {
            id: String::new(),
            name: "grep".into(),
            input: serde_json::Value::Null,
        });
        assert_eq!(s.state, PetState::Tool);
        s.apply(&ServerEvent::Usage {
            cost_usd: Some(1.0),
            tokens: Some(10),
        });
        assert_eq!(s.state, PetState::Tool);
        s.apply(&ServerEvent::Route {
            provider: "anthropic".into(),
            model: "claude-sonnet-5".into(),
            effort: None,
        });
        assert_eq!(s.state, PetState::Tool);
    }

    #[test]
    fn done_holds_then_falls_back_to_idle_on_tick() {
        let mut s = Status::new();
        s.apply(&ServerEvent::TurnDone { reason: None });
        assert_eq!(s.state, PetState::Done);
        let since = s.state_since;
        s.tick(since + Duration::from_millis(500));
        assert_eq!(s.state, PetState::Done);
        s.tick(since + Duration::from_secs(2));
        assert_eq!(s.state, PetState::Idle);
    }

    #[test]
    fn a_decision_answered_returns_waiting_to_thinking() {
        let mut s = Status::new();
        s.apply(&ServerEvent::ApprovalNeeded {
            approval_id: "a".into(),
            tool_call_id: "1".into(),
            name: "grep".into(),
            input: serde_json::Value::Null,
        });
        assert_eq!(s.state, PetState::Waiting);
        s.on_decision();
        assert_eq!(s.state, PetState::Thinking);
    }

    #[test]
    fn reduced_motion_freezes_the_line_glyph() {
        unsafe {
            std::env::set_var("OMNIX_REDUCED_MOTION", "1");
        }
        let mut s = Status::new();
        s.apply(&ServerEvent::TextDelta { text: "hi".into() });
        std::thread::sleep(Duration::from_millis(150));
        let expected = mascot::glyph(PetState::Thinking, 0, true);
        assert!(s.line(true).starts_with(expected));
        unsafe {
            std::env::remove_var("OMNIX_REDUCED_MOTION");
        }
    }
}

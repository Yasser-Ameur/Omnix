//! `/search <text>` in the terminal client, `GET /search`'s
//! hits in a picker over the transcript: each hit's session title, its
//! kind and its snippet, Up and Down to move, Enter to resume that session,
//! Esc to close.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use serde_json::Value;

/// The rows a picker shows at once; the selection scrolls past them.
const SHOWN: usize = 8;

/// The open picker: the query it answers, its hits and the selection.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchPicker {
    pub query: String,
    pub hits: Vec<Value>,
    pub selected: usize,
    /// How many searched sessions dropped their oldest items under the
    /// index cap (the answer's `oldest_indexed`), said in the footer.
    pub older: usize,
}

/// The note for `older` sessions whose oldest items are not indexed, or
/// `None` for none.
pub fn older_note(older: usize) -> Option<String> {
    match older {
        0 => None,
        1 => Some("older items of 1 session are not indexed".into()),
        n => Some(format!("older items of {n} sessions are not indexed")),
    }
}

/// What a key did to the picker.
#[derive(Debug, Clone, PartialEq)]
pub enum Picked {
    /// Nothing to act on yet.
    Stay,
    /// Esc: closed.
    Close,
    /// Enter on a hit: resume this session.
    Open(String),
}

impl SearchPicker {
    pub fn new(query: &str, hits: Vec<Value>) -> SearchPicker {
        SearchPicker {
            query: query.to_string(),
            hits,
            selected: 0,
            older: 0,
        }
    }

    pub fn on_key(&mut self, code: crossterm::event::KeyCode) -> Picked {
        use crossterm::event::KeyCode;
        let n = self.hits.len();
        match code {
            KeyCode::Esc => Picked::Close,
            KeyCode::Up if n > 0 => {
                self.selected = (self.selected + n - 1) % n;
                Picked::Stay
            }
            KeyCode::Down if n > 0 => {
                self.selected = (self.selected + 1) % n;
                Picked::Stay
            }
            KeyCode::Enter => match self.hits.get(self.selected) {
                Some(hit) => hit["session"]
                    .as_str()
                    .map_or(Picked::Close, |s| Picked::Open(s.to_string())),
                None => Picked::Close,
            },
            _ => Picked::Stay,
        }
    }

    /// The picker over `area`'s lower part: a bordered box titled with the
    /// query, one line per hit, the selected one marked.
    pub fn render(&self, frame: &mut Frame, area: Rect, utf8: bool) {
        let note = older_note(self.older);
        let rows = self.hits.len().clamp(1, SHOWN) as u16 + u16::from(note.is_some());
        let height = (rows + 3).min(area.height);
        let rect = Rect {
            x: area.x,
            y: area.y + area.height.saturating_sub(height + 2),
            width: area.width,
            height,
        };
        let marker = if utf8 { "\u{203a} " } else { "> " };
        let first = self.selected.saturating_sub(SHOWN - 1);
        let mut lines: Vec<Line> = self
            .hits
            .iter()
            .enumerate()
            .skip(first)
            .take(SHOWN)
            .map(|(i, hit)| {
                let style = if i == self.selected {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                let lead = if i == self.selected { marker } else { "  " };
                Line::from(Span::styled(format!("{lead}{}", hit_line(hit)), style))
            })
            .collect();
        if lines.is_empty() {
            lines.push(Line::from(Span::styled(
                "no session holds those words",
                Style::default().fg(Color::DarkGray),
            )));
        }
        if let Some(note) = note {
            lines.push(Line::from(Span::styled(
                note,
                Style::default().fg(Color::DarkGray),
            )));
        }
        lines.push(Line::from(Span::styled(
            "\u{2191}\u{2193} move \u{2022} Enter opens \u{2022} Esc closes",
            Style::default().fg(Color::DarkGray),
        )));
        frame.render_widget(Clear, rect);
        frame.render_widget(
            Paragraph::new(lines).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" Search: {} ", self.query)),
            ),
            rect,
        );
    }
}

/// One hit as a picker line: its session's title, the item's kind in
/// words, and the snippet.
pub fn hit_line(hit: &Value) -> String {
    let title = hit["title"].as_str().unwrap_or("New session");
    let kind = match hit["kind"].as_str().unwrap_or_default() {
        "user" => "you",
        "assistant" => "reply",
        "tool.call" => "call",
        "tool.result" => "result",
        other => other,
    };
    let snippet = hit["snippet"].as_str().unwrap_or_default();
    format!("{title} \u{00b7} {kind}: {snippet}")
}

/// `q` as a query string value: every byte but an unreserved one as `%XX`.
pub fn encode(q: &str) -> String {
    let mut out = String::new();
    for b in q.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyCode;
    use serde_json::json;

    fn picker() -> SearchPicker {
        SearchPicker::new(
            "deploy",
            vec![
                json!({"session": "s1", "title": "Ship it", "kind": "user", "snippet": "deploy now", "seq": 3}),
                json!({"session": "s2", "title": null, "kind": "tool.result", "snippet": "deployed ok", "seq": 9}),
            ],
        )
    }

    #[test]
    fn up_and_down_move_wrapping_and_enter_opens_the_hits_session() {
        let mut p = picker();
        assert_eq!(p.on_key(KeyCode::Down), Picked::Stay);
        assert_eq!(p.selected, 1);
        assert_eq!(p.on_key(KeyCode::Down), Picked::Stay);
        assert_eq!(p.selected, 0, "wraps");
        assert_eq!(p.on_key(KeyCode::Up), Picked::Stay);
        assert_eq!(p.on_key(KeyCode::Enter), Picked::Open("s2".into()));
        assert_eq!(p.on_key(KeyCode::Esc), Picked::Close);
        let mut empty = SearchPicker::new("x", vec![]);
        assert_eq!(empty.on_key(KeyCode::Down), Picked::Stay);
        assert_eq!(empty.on_key(KeyCode::Enter), Picked::Close);
    }

    #[test]
    fn a_hit_reads_its_title_kind_and_snippet() {
        let p = picker();
        assert_eq!(hit_line(&p.hits[0]), "Ship it \u{00b7} you: deploy now");
        assert_eq!(
            hit_line(&p.hits[1]),
            "New session \u{00b7} result: deployed ok"
        );
    }

    #[test]
    fn a_query_is_percent_encoded() {
        assert_eq!(encode("cargo test & 50%"), "cargo%20test%20%26%2050%25");
        assert_eq!(encode("é"), "%C3%A9");
    }

    #[test]
    fn the_picker_draws_at_80_by_24() {
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let p = picker();
        terminal.draw(|f| p.render(f, f.area(), true)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains("Search: deploy"), "{screen}");
        assert!(screen.contains("Ship it"), "{screen}");
    }
}

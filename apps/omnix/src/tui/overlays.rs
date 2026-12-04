//! The terminal client's popups and pickers (`docs/omnix.md` 4.10's
//! "Terminal client"): the `@` file popup above the composer, Esc Esc's
//! message picker, `/history`'s and `/rewind`'s two steps, drawn the way
//! the slash popup is (every popup the same): a bordered box
//! on the transcript's last rows, right above the composer, each row its
//! words then one muted line of description, the highlighted row marked
//! `›`, a muted hint line.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line as UiLine, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

use crate::tui::app::{App, Picker, RewindPicker, palette};

/// How many rows a picker shows at once; the window follows the
/// highlighted row.
const WINDOW: usize = 10;

/// The widest a row's words column grows before its description.
const LABEL_COLUMN: usize = 48;

pub(crate) fn row(label: String, note: &str, column: usize, selected: bool) -> UiLine<'static> {
    let (marker, style) = if selected {
        ("\u{203a} ", Style::default().add_modifier(Modifier::BOLD))
    } else {
        ("  ", Style::default())
    };
    let label = crate::tui::rewind::cut_to(&label, column);
    let pad = column.saturating_sub(label.chars().count());
    let mut spans = vec![Span::styled(format!("{marker}{label}"), style)];
    if !note.is_empty() {
        spans.push(Span::styled(
            format!("{}  {note}", " ".repeat(pad)),
            Style::default().fg(palette::INK_3),
        ));
    }
    UiLine::from(spans)
}

/// The words column's width for `labels`: the longest, capped.
pub(crate) fn column<'a>(labels: impl Iterator<Item = &'a str>) -> usize {
    labels
        .map(|l| l.chars().count())
        .max()
        .unwrap_or(0)
        .min(LABEL_COLUMN)
}

pub(crate) fn hint(text: &str) -> UiLine<'static> {
    UiLine::from(Span::styled(
        text.to_string(),
        Style::default().fg(palette::INK_3),
    ))
}

/// A box on `area`'s last rows (the transcript's), right above the composer:
/// the one rectangle and border every popup takes, the slash and `@` popups
/// included.
pub(crate) fn boxed(frame: &mut Frame, area: Rect, title: &str, lines: Vec<UiLine<'static>>) {
    let width = area.width.min(100);
    let height = (lines.len() as u16 + 2).min(area.height);
    let popup = Rect {
        x: area.x,
        y: area.y.saturating_add(area.height).saturating_sub(height),
        width,
        height,
    };
    // The whole rows, not just the box: a row's text right of a box capped
    // at 100 columns would show beside it.
    frame.render_widget(
        Clear,
        Rect {
            width: area.width,
            ..popup
        },
    );
    let block = Block::default()
        .title(title.to_string())
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette::WAIT));
    frame.render_widget(Paragraph::new(lines).block(block), popup);
}

impl App {
    /// The `@` popup: the best matching paths on
    /// the transcript's last rows (`area`), right above the composer, as
    /// the slash popup sits.
    pub(crate) fn render_at_popup(&self, frame: &mut Frame, area: Rect) {
        let rows = self.at_rows();
        let selected = self.at_selected.min(rows.len().saturating_sub(1));
        let labels: Vec<String> = rows.iter().map(|p| format!("@{p}")).collect();
        let width = column(labels.iter().map(String::as_str));
        let mut lines: Vec<UiLine> = labels
            .into_iter()
            .zip(&rows)
            .enumerate()
            .map(|(i, (label, path))| {
                row(
                    label,
                    crate::tui::files::kind_of(path),
                    width,
                    i == selected,
                )
            })
            .collect();
        lines.push(hint("tab or enter to insert it, esc to close"));
        boxed(frame, area, "files", lines);
    }

    /// A list picker: its rows, ten at a time around the highlighted one,
    /// numbered so a digit picks, then `hint_text`.
    pub(crate) fn render_picker<T>(
        &self,
        frame: &mut Frame,
        area: Rect,
        picker: &Picker<T>,
        hint_text: &str,
    ) {
        let start = picker.selected.saturating_sub(WINDOW - 1);
        let numbered: Vec<String> = picker
            .rows
            .iter()
            .enumerate()
            .map(|(i, (label, _))| format!("{}. {label}", i + 1))
            .collect();
        let width = column(numbered.iter().map(String::as_str));
        let mut lines: Vec<UiLine> = numbered
            .into_iter()
            .enumerate()
            .skip(start)
            .take(WINDOW)
            .map(|(i, label)| {
                let note = picker.notes.get(i).map(String::as_str).unwrap_or_default();
                row(label, note, width, i == picker.selected)
            })
            .collect();
        if picker.rows.len() > WINDOW {
            lines.push(hint(&format!(
                "{} of {}",
                picker.selected + 1,
                picker.rows.len()
            )));
        }
        lines.push(hint(hint_text));
        boxed(frame, area, &picker.title, lines);
    }

    /// `/rewind`: the turns, then the three ways back for the chosen one.
    pub(crate) fn render_rewind(&self, frame: &mut Frame, area: Rect, rewind: &RewindPicker) {
        match rewind {
            RewindPicker::Turns(picker) => {
                self.render_picker(frame, area, picker, "enter to pick a turn, esc to close");
            }
            RewindPicker::Mode { turn, selected } => {
                let what = crate::tui::rewind::label(&turn.cut.text);
                let mut lines = vec![UiLine::from(Span::styled(
                    format!("Rewind to before \u{201c}{what}\u{201d}"),
                    Style::default().add_modifier(Modifier::BOLD),
                ))];
                let undo = turn.undo.len();
                let notes = [
                    "fork before this message, the files kept".to_string(),
                    match undo {
                        0 => "no turn from here on left files to undo".to_string(),
                        1 => "undo the files of 1 turn".to_string(),
                        n => format!("undo the files of {n} turns, newest first"),
                    },
                    "undo the files, then fork".to_string(),
                ];
                let labels: Vec<String> = crate::tui::app::REWIND_MODES
                    .iter()
                    .enumerate()
                    .map(|(i, mode)| format!("{}. {mode}", i + 1))
                    .collect();
                let width = column(labels.iter().map(String::as_str));
                for (i, (label, note)) in labels.into_iter().zip(notes).enumerate() {
                    lines.push(row(label, &note, width, i == *selected));
                }
                lines.push(hint("enter to rewind, esc to close"));
                boxed(frame, area, "rewind", lines);
            }
        }
    }
}

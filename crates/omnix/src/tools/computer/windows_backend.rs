//! The Windows `ComputerBackend`: screenshots through `xcap`, input through
//! `enigo` (`docs/omnix.md` 4.16). No sidecar,
//! no telemetry: both crates call the platform APIs directly. macOS and
//! Linux are out of scope for this cut; they would each add their own
//! module behind the same trait.

use std::sync::Mutex;

use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use xcap::{Monitor, Window};

use super::{ComputerBackend, MouseButton, ScrollDirection};

pub struct WindowsBackend {
    enigo: Mutex<Enigo>,
}

impl WindowsBackend {
    pub fn new() -> Result<WindowsBackend, String> {
        let enigo = Enigo::new(&Settings::default()).map_err(|e| e.to_string())?;
        Ok(WindowsBackend {
            enigo: Mutex::new(enigo),
        })
    }
}

fn enigo_button(button: MouseButton) -> Button {
    match button {
        MouseButton::Left => Button::Left,
        MouseButton::Right => Button::Right,
    }
}

/// A chord like `ctrl+shift+p`: every part but the last is a modifier,
/// pressed in order and released in reverse; the last part is the key the
/// chord actually presses, clicked once. A single character with no `+`
/// (`key: "a"`) is just that key clicked.
fn parse_chord(chord: &str) -> Vec<(Key, bool)> {
    let parts: Vec<&str> = chord.split('+').filter(|s| !s.is_empty()).collect();
    let Some((&last, modifiers)) = parts.split_last() else {
        return Vec::new();
    };
    let mut out: Vec<(Key, bool)> = modifiers
        .iter()
        .filter_map(|m| parse_key(m))
        .map(|k| (k, true))
        .collect();
    if let Some(k) = parse_key(last) {
        out.push((k, false));
    }
    out
}

fn parse_key(name: &str) -> Option<Key> {
    let lower = name.to_lowercase();
    Some(match lower.as_str() {
        "ctrl" | "control" => Key::Control,
        "alt" => Key::Alt,
        "shift" => Key::Shift,
        "cmd" | "meta" | "super" | "win" | "windows" => Key::Meta,
        "tab" => Key::Tab,
        "return" | "enter" => Key::Return,
        "escape" | "esc" => Key::Escape,
        "space" => Key::Space,
        "backspace" => Key::Backspace,
        "delete" | "del" => Key::Delete,
        "up" => Key::UpArrow,
        "down" => Key::DownArrow,
        "left" => Key::LeftArrow,
        "right" => Key::RightArrow,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        _ => {
            let mut chars = name.chars();
            let only = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            Key::Unicode(only)
        }
    })
}

impl ComputerBackend for WindowsBackend {
    fn screenshot(&self) -> Result<(Vec<u8>, u32, u32), String> {
        let monitors = Monitor::all().map_err(|e| e.to_string())?;
        let monitor = monitors
            .iter()
            .find(|m| m.is_primary().unwrap_or(false))
            .or_else(|| monitors.first())
            .ok_or_else(|| "no monitor found".to_string())?;
        let image = monitor.capture_image().map_err(|e| e.to_string())?;
        let (w, h) = (image.width(), image.height());
        Ok((image.into_raw(), w, h))
    }

    fn foreground_window_title(&self) -> Option<String> {
        let windows = Window::all().ok()?;
        windows
            .into_iter()
            .find(|w| w.is_focused().unwrap_or(false))
            .and_then(|w| w.title().ok())
    }

    fn click(&self, x: i32, y: i32, button: MouseButton, count: u32) -> Result<(), String> {
        let mut enigo = self.enigo.lock().unwrap_or_else(|p| p.into_inner());
        enigo
            .move_mouse(x, y, Coordinate::Abs)
            .map_err(|e| e.to_string())?;
        for _ in 0..count {
            enigo
                .button(enigo_button(button), Direction::Click)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn drag(&self, from: (i32, i32), to: (i32, i32)) -> Result<(), String> {
        let mut enigo = self.enigo.lock().unwrap_or_else(|p| p.into_inner());
        enigo
            .move_mouse(from.0, from.1, Coordinate::Abs)
            .map_err(|e| e.to_string())?;
        enigo
            .button(Button::Left, Direction::Press)
            .map_err(|e| e.to_string())?;
        enigo
            .move_mouse(to.0, to.1, Coordinate::Abs)
            .map_err(|e| e.to_string())?;
        enigo
            .button(Button::Left, Direction::Release)
            .map_err(|e| e.to_string())
    }

    fn move_mouse(&self, x: i32, y: i32) -> Result<(), String> {
        self.enigo
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .move_mouse(x, y, Coordinate::Abs)
            .map_err(|e| e.to_string())
    }

    fn scroll(&self, direction: ScrollDirection, amount: i32) -> Result<(), String> {
        let mut enigo = self.enigo.lock().unwrap_or_else(|p| p.into_inner());
        let (axis, length) = match direction {
            ScrollDirection::Up => (Axis::Vertical, -amount),
            ScrollDirection::Down => (Axis::Vertical, amount),
            ScrollDirection::Left => (Axis::Horizontal, -amount),
            ScrollDirection::Right => (Axis::Horizontal, amount),
        };
        enigo.scroll(length, axis).map_err(|e| e.to_string())
    }

    fn type_text(&self, text: &str) -> Result<(), String> {
        self.enigo
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .text(text)
            .map_err(|e| e.to_string())
    }

    fn key(&self, chord: &str) -> Result<(), String> {
        let mut enigo = self.enigo.lock().unwrap_or_else(|p| p.into_inner());
        let keys = parse_chord(chord);
        if keys.is_empty() {
            return Err(format!("`{chord}` named no recognised key"));
        }
        for (key, is_modifier) in &keys {
            if *is_modifier {
                enigo
                    .key(*key, Direction::Press)
                    .map_err(|e| e.to_string())?;
            }
        }
        if let Some((key, _)) = keys.last() {
            enigo
                .key(*key, Direction::Click)
                .map_err(|e| e.to_string())?;
        }
        for (key, is_modifier) in keys.iter().rev() {
            if *is_modifier {
                enigo
                    .key(*key, Direction::Release)
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chord_splits_modifiers_from_the_trailing_key() {
        let chord = parse_chord("ctrl+shift+p");
        assert_eq!(
            chord,
            vec![
                (Key::Control, true),
                (Key::Shift, true),
                (Key::Unicode('p'), false)
            ]
        );
    }

    #[test]
    fn a_bare_key_has_no_modifiers() {
        assert_eq!(parse_chord("escape"), vec![(Key::Escape, false)]);
    }

    /// Run by hand on a Windows desktop (`cargo test -p omnix --features
    /// mic -- --ignored windows_backend`), never in CI: it
    /// needs a real, unlocked desktop session. It is the one native check of
    /// the Windows backend `docs/omnix.md` 4.16 names.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn a_real_screenshot_has_a_sane_size() {
        let backend = WindowsBackend::new().expect("Enigo::new should succeed on a real desktop");
        let (pixels, w, h) = backend.screenshot().expect("a real monitor should capture");
        assert!(w > 0 && h > 0, "captured a {w}x{h} image");
        assert_eq!(pixels.len(), (w * h * 4) as usize);
    }
}

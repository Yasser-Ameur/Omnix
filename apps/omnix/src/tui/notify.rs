//! Terminal notifications (`docs/omnix.md` 4.10's
//! "Terminal client"): an approval waiting, a failed turn, or a session not
//! on screen finishing its turn writes OSC 9, OSC 777 where the terminal
//! takes it, and the bell. `/notify off` turns them off in
//! `~/.omnix/tui.json`. Gemini CLI's `terminalNotifications.ts` writes the
//! same three (`ESC ] 9 ;`, `ESC ] 777 ; notify ;`, BEL) and caps the body;
//! the wording and the code here are this client's own.

use std::path::Path;

use serde_json::{Value, json};

/// The terminal client's own settings file under the Omnix home.
pub const FILE_NAME: &str = "tui.json";

/// The longest notification text sent, Gemini's body cap.
const MAX_CHARS: usize = 180;

/// Whether notifications are on: `notify` in `tui.json`, on when the file
/// or the key is missing or unreadable.
pub fn enabled(home: &Path) -> bool {
    read(home)["notify"].as_bool().unwrap_or(true)
}

fn read(home: &Path) -> Value {
    std::fs::read_to_string(home.join(FILE_NAME))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// Writes `notify` into `tui.json`, every other key kept, through a
/// temporary file renamed over it. A file that exists but does not parse
/// is refused rather than overwritten, so a hand edit is never lost.
pub fn set_enabled(home: &Path, on: bool) -> std::io::Result<()> {
    let path = home.join(FILE_NAME);
    let mut value = match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(v) if v.is_object() => v,
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{} is not a JSON object", path.display()),
                ));
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(e),
    };
    value["notify"] = json!(on);
    std::fs::create_dir_all(home)?;
    let tmp = home.join(format!("{FILE_NAME}.tmp"));
    std::fs::write(
        &tmp,
        serde_json::to_string_pretty(&value).unwrap_or_default(),
    )?;
    std::fs::rename(&tmp, &path)
}

/// Whether the terminal takes OSC 777 (`notify`): a VTE terminal, foot,
/// rxvt, WezTerm and Ghostty do. `var` reads an environment variable.
pub fn takes_osc777(var: &dyn Fn(&str) -> Option<String>) -> bool {
    let term = var("TERM").unwrap_or_default();
    let program = var("TERM_PROGRAM").unwrap_or_default().to_lowercase();
    var("VTE_VERSION").is_some()
        || term.starts_with("foot")
        || term.contains("rxvt")
        || matches!(program.as_str(), "wezterm" | "ghostty")
}

/// The bytes one notification writes: OSC 9 with `Omnix | <text>`, OSC
/// 777 with the title and text (`;` read as `:` so the text cannot end the
/// sequence early) when `osc777`, then BEL. Control characters are dropped
/// and the text cut at 180 characters.
pub fn sequence(text: &str, osc777: bool) -> String {
    let clean: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_CHARS)
        .collect();
    let clean = clean.trim();
    let mut out = format!("\u{1b}]9;Omnix | {clean}\u{7}");
    if osc777 {
        out.push_str(&format!(
            "\u{1b}]777;notify;Omnix;{}\u{7}",
            clean.replace(';', ":")
        ));
    }
    out.push('\u{7}');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_is_on_by_default_and_off_survives_with_other_keys_kept() {
        let home = tempfile::tempdir().unwrap();
        assert!(enabled(home.path()));
        std::fs::write(home.path().join(FILE_NAME), r#"{"theme":"dark"}"#).unwrap();
        set_enabled(home.path(), false).unwrap();
        assert!(!enabled(home.path()));
        let kept: Value =
            serde_json::from_str(&std::fs::read_to_string(home.path().join(FILE_NAME)).unwrap())
                .unwrap();
        assert_eq!(kept, json!({"theme": "dark", "notify": false}));
        set_enabled(home.path(), true).unwrap();
        assert!(enabled(home.path()));
        std::fs::write(home.path().join(FILE_NAME), "not json").unwrap();
        assert!(set_enabled(home.path(), false).is_err());
        assert_eq!(
            std::fs::read_to_string(home.path().join(FILE_NAME)).unwrap(),
            "not json"
        );
    }

    #[test]
    fn a_notification_is_osc_9_then_osc_777_where_taken_then_the_bell() {
        assert_eq!(
            sequence("Approval needed: run this; now\n", false),
            "\u{1b}]9;Omnix | Approval needed: run this; now\u{7}\u{7}"
        );
        assert_eq!(
            sequence("a;b", true),
            "\u{1b}]9;Omnix | a;b\u{7}\u{1b}]777;notify;Omnix;a:b\u{7}\u{7}"
        );
        assert_eq!(
            sequence(&"z".repeat(500), false).matches('z').count(),
            MAX_CHARS
        );
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert!(takes_osc777(&env(&[("VTE_VERSION", "7600")])));
        assert!(takes_osc777(&env(&[("TERM_PROGRAM", "WezTerm")])));
        assert!(!takes_osc777(&env(&[("WT_SESSION", "x")])));
    }
}

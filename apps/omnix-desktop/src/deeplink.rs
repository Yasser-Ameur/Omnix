//! `omnix://` links. Two exist: `omnix://open?folder=<path>`
//! asks to start a session in that folder, and `omnix://session/<id>` opens
//! one. Anything else is refused, whatever it asks, so a link can never
//! install or run anything, and an open link names an existing local
//! folder by its full path or is refused too; the page then asks before it
//! opens it (`ui/js/links.js`). `nsis/hooks.nsh` holds the scheme's
//! registration (`HKCU\Software\Classes\omnix`), which the installer turns
//! on beside the single-instance handoff:
//! `deep_link_take` hands the page the link the app started with, and
//! `dispatch` hands it one a second launch passed on.

use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};
use tauri::{AppHandle, Manager};

/// What a link asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Open { folder: String },
    Session { id: String },
}

/// Reads one link, or says why it is refused. A `#fragment` is cut first.
pub fn parse(link: &str) -> Result<Action, String> {
    let rest = strip_scheme(link).ok_or("not an omnix:// link")?;
    let rest = rest.split('#').next().unwrap_or_default();
    let (target, query) = rest.split_once('?').unwrap_or((rest, ""));
    let target = target.strip_suffix('/').unwrap_or(target);
    if let Some(id) = target.strip_prefix("session/") {
        let id = decode(id)?;
        let fine = !id.is_empty()
            && id.len() <= 64
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !fine || !query.is_empty() {
            return Err("a session link names one session id and nothing else".into());
        }
        return Ok(Action::Session { id });
    }
    if target == "open" {
        let mut folder = None;
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            match pair.split_once('=') {
                Some(("folder", value)) if folder.is_none() => folder = Some(decode(value)?),
                _ => return Err("an open link takes one folder and nothing else".into()),
            }
        }
        let folder = folder.ok_or("an open link names a folder")?;
        check_folder(&folder, cfg!(windows))?;
        return Ok(Action::Open { folder });
    }
    Err("only open and session links exist".into())
}

fn is_sep(c: char) -> bool {
    c == '/' || c == '\\'
}

/// A folder a link may name: never a network path (two separators first,
/// in any mix: `\\`, `//`, `/\`, `\/`), never a `..` segment, and a full
/// path: `<letter>:\` or `<letter>:/` on Windows, where a lone leading
/// separator is relative to the current drive, else `/`.
pub(crate) fn check_folder(folder: &str, windows: bool) -> Result<(), String> {
    let mut chars = folder.chars();
    if chars.next().is_some_and(is_sep) && chars.next().is_some_and(is_sep) {
        return Err("a network folder is not opened from a link".into());
    }
    if folder.split(is_sep).any(|segment| segment == "..") {
        return Err("a folder link may not hold a .. segment".into());
    }
    let b = folder.as_bytes();
    let full = if windows {
        b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && is_sep(b[2] as char)
    } else {
        folder.starts_with('/')
    };
    if !full {
        return Err("the folder must be a full path".into());
    }
    Ok(())
}

fn strip_scheme(link: &str) -> Option<&str> {
    let (scheme, rest) = link.split_once("://")?;
    scheme.eq_ignore_ascii_case("omnix").then_some(rest)
}

/// Percent decoding, `+` read as a space, refusing a malformed escape or
/// bytes that are not UTF-8, and a control character once decoded.
fn decode(text: &str) -> Result<String, String> {
    let bad = || "the link is not encoded correctly".to_string();
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = text.get(i + 1..i + 3).ok_or_else(bad)?;
                out.push(u8::from_str_radix(hex, 16).map_err(|_| bad())?);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    let decoded = String::from_utf8(out).map_err(|_| bad())?;
    if decoded.chars().any(|c| c.is_control() || is_format(c)) {
        return Err(bad());
    }
    Ok(decoded)
}

/// A character that changes how text around it reads without showing
/// itself: the bidi embeddings, overrides and isolates and the zero width
/// ones. The page's confirm card is where the person reads a link's
/// folder, so a link carrying one is refused.
fn is_format(c: char) -> bool {
    matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

/// What the page is handed for the first `omnix:` argument after the
/// program name: `{kind: "open", folder}` for a folder that exists,
/// `{kind: "session", id}`, or `{kind: "refused", link, reason}`; `None`
/// with no link.
pub fn from_argv(argv: impl IntoIterator<Item = String>) -> Option<Value> {
    let link = argv
        .into_iter()
        .skip(1)
        .find(|a| strip_scheme(a).is_some())?;
    let refused = |reason: String| json!({"kind": "refused", "link": link, "reason": reason});
    Some(match parse(&link) {
        Ok(Action::Open { folder }) if std::path::Path::new(&folder).is_dir() => {
            json!({"kind": "open", "folder": folder})
        }
        Ok(Action::Open { folder }) => refused(format!("{folder} is not a folder on this machine")),
        Ok(Action::Session { id }) => json!({"kind": "session", "id": id}),
        Err(reason) => refused(reason),
    })
}

/// The process's argv as text, a part that is not Unicode kept lossily, so
/// it reads as a refused link rather than a panic.
fn args() -> impl Iterator<Item = String> {
    std::env::args_os().map(|a| a.to_string_lossy().into_owned())
}

/// What the page is handed for a plain folder named on the command line:
/// the same `{kind: "open", folder}` an open link
/// gives, marked `source: "launch"` so the card says a launch asked,
/// through the same [`check_folder`] and the same confirm card
/// (`ui/js/links.js`), or `{kind: "refused", link, reason}`.
pub fn folder_payload(folder: &str) -> Value {
    let refused = |reason: String| json!({"kind": "refused", "link": folder, "reason": reason});
    match check_folder(folder, cfg!(windows)) {
        Err(reason) => refused(reason),
        Ok(()) if std::path::Path::new(folder).is_dir() => {
            json!({"kind": "open", "folder": folder, "source": "launch"})
        }
        Ok(()) => refused(format!("{folder} is not a folder on this machine")),
    }
}

static TAKEN: AtomicBool = AtomicBool::new(false);

/// The link this process started with, or else the plain folder it was
/// started with, once:
/// the page asks at boot, and a reload asks again and gets nothing.
/// Asking also tells the app the page has booted, so the links a second
/// launch delivered meanwhile are sent now (`lifecycle::page_ready`).
#[tauri::command]
pub fn deep_link_take(app: AppHandle) -> Option<Value> {
    let first = if TAKEN.swap(true, Ordering::SeqCst) {
        None
    } else {
        from_argv(args()).or_else(|| {
            let cwd = std::env::current_dir().ok()?;
            let folder = crate::lifecycle::launch_from_args(args(), &cwd).folder?;
            Some(folder_payload(&folder.to_string_lossy()))
        })
    };
    crate::lifecycle::page_ready(&app);
    first
}

/// A second launch's argv, passed on by the single-instance handoff: the
/// window comes forward and the page acts on the link (`omnix://deep-link`),
/// kept until the page has booted (`lifecycle::deliver`).
pub fn dispatch(app: &AppHandle, argv: Vec<String>) {
    let Some(payload) = from_argv(argv) else {
        return;
    };
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
    crate::lifecycle::deliver(app, payload);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(link: &str) -> Vec<String> {
        vec!["omnix-desktop.exe".into(), link.into()]
    }

    fn open(folder: &str) -> Result<Action, String> {
        Ok(Action::Open {
            folder: folder.into(),
        })
    }

    #[test]
    fn an_open_link_names_a_full_folder_path() {
        if cfg!(windows) {
            assert_eq!(
                parse("omnix://open?folder=C%3A%5Cwork%5Cmy%20app"),
                open("C:\\work\\my app")
            );
            assert_eq!(parse("OMNIX://open/?folder=C:/work"), open("C:/work"));
            assert_eq!(
                parse("omnix://open?folder=C:/my+app"),
                open("C:/my app"),
                "+ is a space"
            );
            assert_eq!(
                parse("omnix://open?folder=C:/a%2Bb#frag"),
                open("C:/a+b"),
                "an escaped + stays, a fragment is cut"
            );
            assert_eq!(
                parse("omnix://open?folder=C:/a/..b/c.."),
                open("C:/a/..b/c.."),
                "a name with dots is not a .. segment"
            );
        } else {
            assert_eq!(parse("omnix://open?folder=/home/me"), open("/home/me"));
        }
    }

    #[test]
    fn a_session_link_names_one_id() {
        let session = Ok(Action::Session {
            id: "6ab9051702019b34".into(),
        });
        assert_eq!(parse("omnix://session/6ab9051702019b34"), session);
        assert_eq!(parse("omnix://session/6ab9051702019b34/"), session);
        assert_eq!(parse("omnix://session/6ab9051702019b34#x"), session);
    }

    #[test]
    fn anything_that_would_install_or_run_is_refused() {
        for link in [
            "omnix://install?plugin=https://evil.example/p.zip",
            "omnix://run?command=calc.exe",
            "omnix://plugin/add?url=x",
            "omnix://open?folder=C:/work&run=calc",
            "omnix://open?folder=C:/a&folder=C:/b",
            "omnix://open",
            "omnix://open?folder=",
            "omnix://open?folder=relative/path",
            "omnix://open?folder=C:/work%00",
            "omnix://open?folder=C:/work%zz",
            "omnix://open?folder=C:/work%",
            "omnix://open#?folder=C:/work",
            "omnix://session/",
            "omnix://session/../../etc",
            "omnix://session/abc?then=run",
            "omnix://session/a%20b",
            "omnix://session/a+b",
            "omnixx://session/abc",
            "https://session/abc",
        ] {
            assert!(parse(link).is_err(), "{link} must be refused");
        }
    }

    /// Network paths in every separator mix, `..` anywhere, and a path
    /// that is not full on Windows (drive relative, drive less or bare).
    #[test]
    fn a_folder_is_local_full_and_never_climbs() {
        for folder in [
            r"\\attacker\share",
            "//attacker/share",
            r"/\attacker\share",
            r"\/attacker/share",
            r"\\?\C:\work",
            r"\\.\pipe\x",
            r"C:\work\..\..\Windows",
            "C:/work/../x",
            "C:/work/..",
            r"..\work",
            "/x",
            r"\x",
            "C:work",
            "C:",
            "work",
            "",
        ] {
            assert!(check_folder(folder, true).is_err(), "{folder:?} on Windows");
        }
        for folder in [r"C:\work", "C:/work", r"d:\a b\c"] {
            assert_eq!(check_folder(folder, true), Ok(()), "{folder:?} on Windows");
        }
        assert_eq!(check_folder("/home/me", false), Ok(()));
        for folder in ["//host/x", r"/\host", "/home/../etc", "home", r"C:\work"] {
            assert!(check_folder(folder, false).is_err(), "{folder:?} elsewhere");
        }
        assert!(parse(r"omnix://open?folder=%2F%5Cattacker%5Cshare").is_err());
        assert!(parse("omnix://open?folder=C:/work/%2E%2E/x").is_err());
    }

    /// Bidi controls and zero width characters, escaped or raw, in a folder
    /// or a session id.
    #[test]
    fn a_character_that_hides_or_reorders_text_is_refused() {
        for c in [
            '\u{200B}', '\u{200C}', '\u{200D}', '\u{200E}', '\u{200F}', '\u{202A}', '\u{202B}',
            '\u{202C}', '\u{202D}', '\u{202E}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
            '\u{FEFF}',
        ] {
            let mut utf8 = [0; 4];
            let escaped: String = c
                .encode_utf8(&mut utf8)
                .bytes()
                .map(|b| format!("%{b:02X}"))
                .collect();
            for link in [
                format!("omnix://open?folder=C:/work{escaped}exe.txt"),
                format!("omnix://open?folder=C:/work{c}"),
                format!("omnix://session/abc{escaped}"),
            ] {
                assert!(parse(&link).is_err(), "{link:?}");
            }
        }
        if cfg!(windows) {
            assert_eq!(
                parse("omnix://open?folder=C:/caf%C3%A9"),
                open("C:/café"),
                "other non ASCII text still opens"
            );
        }
    }

    #[test]
    fn argv_hands_the_page_the_first_link_or_why_it_was_refused() {
        assert_eq!(
            from_argv(argv("omnix://session/s1")),
            Some(json!({"kind": "session", "id": "s1"}))
        );
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().to_string_lossy().into_owned();
        let link = format!("omnix://open?folder={folder}");
        assert_eq!(
            from_argv(argv(&link)),
            Some(json!({"kind": "open", "folder": folder}))
        );
        let file = dir.path().join("f.txt");
        std::fs::write(&file, "x").unwrap();
        for missing in [file, dir.path().join("gone")] {
            let link = format!("omnix://open?folder={}", missing.to_string_lossy());
            let refused = from_argv(argv(&link)).unwrap();
            assert_eq!(refused["kind"], "refused", "{link}");
        }
        let refused = from_argv(argv("omnix://run?command=calc")).unwrap();
        assert_eq!(refused["kind"], "refused");
        assert_eq!(refused["link"], "omnix://run?command=calc");
        assert_eq!(from_argv(vec!["omnix-desktop.exe".into()]), None);
        assert_eq!(
            from_argv(vec!["omnix://session/s1".into()]),
            None,
            "the program name is never a link"
        );
    }

    /// The installer runs the hook, which registers the scheme for the
    /// current user, the app's own exe opening each link, and its
    /// uninstaller removes it.
    #[test]
    fn the_scheme_registration_is_wired() {
        // The single-instance handoff carries a
        // second launch's argv to `dispatch`, so the installer registers
        // the scheme.
        let conf: Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let nsis = &conf["bundle"]["windows"]["nsis"];
        assert_eq!(nsis["installMode"], "currentUser");
        assert_eq!(nsis["installerHooks"], "nsis/hooks.nsh");
        let hooks = include_str!("../nsis/hooks.nsh");
        let key = r#"HKCU "Software\Classes\omnix""#;
        assert!(hooks.contains(&format!(r#"WriteRegStr {key} "URL Protocol" """#)));
        assert!(hooks.contains(
            r#"WriteRegStr HKCU "Software\Classes\omnix\shell\open\command" "" '"$INSTDIR\${MAINBINARYNAME}.exe" "%1"'"#
        ));
        assert!(hooks.contains(&format!("DeleteRegKey {key}")));
    }
}

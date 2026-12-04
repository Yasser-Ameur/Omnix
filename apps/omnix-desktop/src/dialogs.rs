//! The folder and file pickers behind `commands::pick_folder` and
//! `commands::pick_files`. On Windows each is the shell's own modern picker,
//! `IFileOpenDialog`, called in process through COM with the `windows`
//! crate the tree already links (no dialog plugin, whose build script
//! Windows Application Control can refuse to run). Each
//! runs on the blocking pool thread its command hands it, owned by the app's
//! HWND so it opens modal and on top. Before this, the same dialog came
//! through a script host child process that compiled C# on every click.

use serde_json::Value;

/// `HRESULT_FROM_WIN32(ERROR_CANCELLED)`, what `IModalWindow::Show` answers
/// when the user closes the dialog without picking.
#[cfg(any(windows, test))]
const CANCELLED: i32 = 0x8007_04C7_u32 as i32;

/// Every failed COM call's error, `Show`'s included: `what`, then the
/// system's message and the HRESULT, the shape `windows::core::Error`
/// displays.
#[cfg(any(windows, test))]
fn failure(what: &str, hr: i32, message: &str) -> String {
    if message.is_empty() {
        format!("{what}: {hr:#010X}")
    } else {
        format!("{what}: {message} ({hr:#010X})")
    }
}

/// `Show`'s HRESULT as whether the user picked (`true`) or cancelled
/// (`false`); any other failure is an error named after `what`.
#[cfg(any(windows, test))]
fn shown(hr: i32, message: &str, what: &str) -> Result<bool, String> {
    match hr {
        0 => Ok(true),
        CANCELLED => Ok(false),
        _ => Err(failure(what, hr, message)),
    }
}

/// A `SIGDN_FILESYSPATH` display name as a path, up to its first NUL.
#[cfg(any(windows, test))]
fn wide_path(wide: &[u16]) -> String {
    let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..end])
}

/// The folder the user picked, `None` when they cancel.
#[cfg(windows)]
pub fn pick_folder_native(window: &tauri::Window) -> Result<Option<String>, String> {
    use windows::Win32::UI::Shell::{FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS};
    let hwnd = window.hwnd().map_err(|e| format!("window handle: {e}"))?;
    let what = "folder dialog";
    let paths = win::open(
        hwnd.0,
        "Open a project folder",
        FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM,
        what,
    )?;
    Ok(paths.into_iter().next())
}

#[cfg(not(windows))]
pub fn pick_folder_native(_window: &tauri::Window) -> Result<Option<String>, String> {
    Err(
        "the folder picker ships with the installer on this platform; type the path instead"
            .to_string(),
    )
}

/// The files the user picked, empty when they cancel.
#[cfg(windows)]
pub fn pick_files_native(window: &tauri::Window) -> Result<Vec<String>, String> {
    use windows::Win32::UI::Shell::{FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM};
    let hwnd = window.hwnd().map_err(|e| format!("window handle: {e}"))?;
    win::open(
        hwnd.0,
        "Attach files",
        FOS_FORCEFILESYSTEM | FOS_ALLOWMULTISELECT | FOS_FILEMUSTEXIST,
        "file dialog",
    )
}

#[cfg(not(windows))]
pub fn pick_files_native(_window: &tauri::Window) -> Result<Vec<String>, String> {
    Err("the file picker ships with the installer on this platform; drop the files on the composer instead".to_string())
}

#[cfg(windows)]
mod win {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
        CoInitializeEx, CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::UI::Shell::{
        FILEOPENDIALOGOPTIONS, FileOpenDialog, IFileOpenDialog, IShellItem, SIGDN_FILESYSPATH,
    };
    use windows::core::HSTRING;

    /// Balances a successful `CoInitializeEx` on this thread.
    struct Apartment;

    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    /// Opens the dialog owned by `owner` and answers every picked path, none
    /// on cancel. COM is initialised single threaded on the calling thread
    /// for the call alone; each interface is a `windows` smart pointer,
    /// released when it drops, before the apartment closes.
    pub fn open(
        owner: *mut core::ffi::c_void,
        title: &str,
        options: FILEOPENDIALOGOPTIONS,
        what: &str,
    ) -> Result<Vec<String>, String> {
        let err = |e: windows::core::Error| super::failure(what, e.code().0, &e.message());
        let init =
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        // S_FALSE (already initialised here) still needs its CoUninitialize;
        // RPC_E_CHANGED_MODE is a failure that must not be balanced.
        init.ok().map_err(err)?;
        let _apartment = Apartment;
        let dialog: IFileOpenDialog =
            unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }
                .map_err(err)?;
        unsafe {
            dialog.SetTitle(&HSTRING::from(title)).map_err(err)?;
            let current = dialog.GetOptions().map_err(err)?;
            dialog.SetOptions(current | options).map_err(err)?;
        }
        if std::env::var_os("OMNIX_DESKTOP_LOG").is_some() {
            eprintln!("{what}: Show at {} ms", super::epoch_ms());
        }
        let (hr, message) = match unsafe { dialog.Show(Some(HWND(owner))) } {
            Ok(()) => (0, String::new()),
            Err(e) => (e.code().0, e.message()),
        };
        if !super::shown(hr, &message, what)? {
            return Ok(Vec::new());
        }
        let items = unsafe { dialog.GetResults() }.map_err(err)?;
        let count = unsafe { items.GetCount() }.map_err(err)?;
        let mut paths = Vec::with_capacity(count as usize);
        for i in 0..count {
            let item = unsafe { items.GetItemAt(i) }.map_err(err)?;
            paths.push(path_of(&item).map_err(err)?);
        }
        Ok(paths)
    }

    fn path_of(item: &IShellItem) -> windows::core::Result<String> {
        let name = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH)? };
        let path = super::wide_path(unsafe { name.as_wide() });
        unsafe { CoTaskMemFree(Some(name.0 as *const _)) };
        Ok(path)
    }
}

/// Milliseconds since the epoch, for the `OMNIX_DESKTOP_LOG` line that
/// times a click against the dialog's appearance.
#[cfg(windows)]
fn epoch_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// The server's own cap (`apps/omnix/src/serve.rs`): a larger file is
/// named with `data: null` rather than read, and the strip refuses it.
const MAX_ATTACHMENT_BYTES: u64 = 10 * 1024 * 1024;

/// `{name, mime, bytes, data}` per path, `data` base64 or null when the
/// file is over the cap or unreadable. The type comes from the extension:
/// the four image types the server accepts, `text/plain` for anything else,
/// which the server's own extension rule then accepts or refuses by name.
pub fn picked_files(paths: &[String]) -> Vec<Value> {
    paths
        .iter()
        .map(|path| {
            let p = std::path::Path::new(path);
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.clone());
            let ext = p
                .extension()
                .map(|e| e.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            let mime = match ext.as_str() {
                "png" => "image/png",
                "jpg" | "jpeg" => "image/jpeg",
                "gif" => "image/gif",
                "webp" => "image/webp",
                _ => "",
            };
            let bytes = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
            let data = if bytes <= MAX_ATTACHMENT_BYTES {
                std::fs::read(p)
                    .ok()
                    .map(|b| omnix::tools::computer::base64_encode(&b))
            } else {
                None
            };
            serde_json::json!({"name": name, "mime": mime, "bytes": bytes, "data": data})
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picked_file_carries_its_name_type_size_and_base64() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("Square.PNG");
        std::fs::write(&png, b"\x89PNG").unwrap();
        let notes = dir.path().join("notes.md");
        std::fs::write(&notes, b"hi").unwrap();
        let rows = picked_files(&[
            png.display().to_string(),
            notes.display().to_string(),
            dir.path().join("gone.txt").display().to_string(),
        ]);
        assert_eq!(rows[0]["name"], "Square.PNG");
        assert_eq!(rows[0]["mime"], "image/png");
        assert_eq!(rows[0]["bytes"], 4);
        assert_eq!(rows[0]["data"], "iVBORw==");
        assert_eq!(rows[1]["mime"], "");
        assert_eq!(rows[1]["data"], "aGk=");
        assert!(rows[2]["data"].is_null());
    }

    #[test]
    fn a_cancel_is_no_pick_and_any_other_failure_is_an_error() {
        assert_eq!(shown(0, "", "folder dialog"), Ok(true));
        assert_eq!(
            shown(0x8007_04C7_u32 as i32, "cancelled", "folder dialog"),
            Ok(false)
        );
        // E_ACCESSDENIED, and HRESULT_FROM_WIN32(ERROR_INVALID_WINDOW_HANDLE).
        assert_eq!(
            shown(0x8007_0005_u32 as i32, "Access is denied.", "file dialog"),
            Err("file dialog: Access is denied. (0x80070005)".to_string())
        );
        assert_eq!(
            shown(0x8007_0578_u32 as i32, "", "folder dialog"),
            Err("folder dialog: 0x80070578".to_string())
        );
    }

    /// `Show`'s failure and every other call's read the same way: what
    /// `windows::core::Error` itself displays, after the dialog's name.
    #[cfg(windows)]
    #[test]
    fn a_show_failure_and_any_other_call_failure_share_one_shape() {
        let e = windows::core::Error::from_hresult(windows::core::HRESULT(0x8007_0005_u32 as i32));
        let other = failure("folder dialog", e.code().0, &e.message());
        assert_eq!(other, format!("folder dialog: {e}"));
        assert_eq!(shown(e.code().0, &e.message(), "folder dialog"), Err(other));
    }

    #[test]
    fn a_filesystem_path_is_read_up_to_its_nul() {
        let mut wide: Vec<u16> = r"C:\Users\Zoë\projets\日本".encode_utf16().collect();
        wide.push(0);
        wide.extend("junk".encode_utf16());
        assert_eq!(wide_path(&wide), r"C:\Users\Zoë\projets\日本");
        assert_eq!(wide_path(&[]), "");
    }

    #[test]
    fn no_picker_spawns_the_old_script_host() {
        for (file, source) in [
            ("commands.rs", include_str!("commands.rs")),
            ("dialogs.rs", include_str!("dialogs.rs")),
            ("main.rs", include_str!("main.rs")),
        ] {
            let lower = source.to_ascii_lowercase();
            assert!(
                !lower.contains(concat!("power", "shell")),
                "{file} still names it"
            );
        }
    }
}

//! `computer`: one tool, eleven member actions (`docs/omnix.md` 4.16, third
//! paragraph): `screenshot`, `left_click`, `right_click`, `double_click`,
//! `left_click_drag`, `mouse_move`, `scroll`, `type`, `key`, `wait`, `zoom`.
//! Level 3 by default: every action is `Proposed` unless the foreground
//! window matches an app the session configured, at a tier (`view`, `click`,
//! `full`) that covers it. Off until a caller builds one at all
//! (`ComputerTools::maybe_new`); `apps/omnix/src/config.rs`'s `[computer]
//! enabled = false` is what keeps it out of a session's handler entirely.
//!
//! No image or base64 crate: a screenshot crosses the wire as PNG bytes this
//! module encodes itself (`encode_png`, RGBA8, stored/uncompressed deflate
//! blocks) from the raw pixels a `ComputerBackend` hands back, base64'd by
//! `base64_encode`. Both are small, well known formats and the two crates
//! this feature is allowed (`xcap`, `enigo`) are spent on capture and input,
//! not codecs (`docs/omnix.md` 4.16).

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use crate::model::{ToolHandler, ToolOutcome, ToolSpec};

#[cfg(windows)]
pub mod windows_backend;

/// A screenshot's longest side, in pixels, before it enters a tool result
/// (`docs/omnix.md` 4.16): screenshots are downscaled to the model's image
/// limit before they enter the log.
pub const MAX_IMAGE_SIDE: u32 = 1568;

/// One session's grant for one app, in the order Claude desktop uses them:
/// each tier includes everything the one before it allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    ViewOnly,
    ClickOnly,
    Full,
}

impl Tier {
    pub fn parse(s: &str) -> Option<Tier> {
        match s {
            "view" => Some(Tier::ViewOnly),
            "click" => Some(Tier::ClickOnly),
            "full" => Some(Tier::Full),
            _ => None,
        }
    }
}

/// The eleven member actions the `computer` tool's `action` field names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Screenshot,
    LeftClick,
    RightClick,
    DoubleClick,
    LeftClickDrag,
    MouseMove,
    Scroll,
    Type,
    Key,
    Wait,
    Zoom,
}

/// Every member action, in the order `docs/omnix.md` 4.16 lists them; the
/// tier table test walks this against every `Tier`.
pub const ALL_ACTIONS: [Action; 11] = [
    Action::Screenshot,
    Action::LeftClick,
    Action::RightClick,
    Action::DoubleClick,
    Action::LeftClickDrag,
    Action::MouseMove,
    Action::Scroll,
    Action::Type,
    Action::Key,
    Action::Wait,
    Action::Zoom,
];

impl Action {
    fn parse(s: &str) -> Option<Action> {
        Some(match s {
            "screenshot" => Action::Screenshot,
            "left_click" => Action::LeftClick,
            "right_click" => Action::RightClick,
            "double_click" => Action::DoubleClick,
            "left_click_drag" => Action::LeftClickDrag,
            "mouse_move" => Action::MouseMove,
            "scroll" => Action::Scroll,
            "type" => Action::Type,
            "key" => Action::Key,
            "wait" => Action::Wait,
            "zoom" => Action::Zoom,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Action::Screenshot => "screenshot",
            Action::LeftClick => "left_click",
            Action::RightClick => "right_click",
            Action::DoubleClick => "double_click",
            Action::LeftClickDrag => "left_click_drag",
            Action::MouseMove => "mouse_move",
            Action::Scroll => "scroll",
            Action::Type => "type",
            Action::Key => "key",
            Action::Wait => "wait",
            Action::Zoom => "zoom",
        }
    }

    /// The lowest tier that allows this action (`docs/omnix.md` 4.16: "view
    /// only allows screenshot, zoom, wait and mouse_move; click only adds
    /// the clicks, scroll and drag; full adds type and key").
    pub fn min_tier(self) -> Tier {
        match self {
            Action::Screenshot | Action::Zoom | Action::Wait | Action::MouseMove => Tier::ViewOnly,
            Action::LeftClick
            | Action::RightClick
            | Action::DoubleClick
            | Action::LeftClickDrag
            | Action::Scroll => Tier::ClickOnly,
            Action::Type | Action::Key => Tier::Full,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum MouseButton {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy)]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

/// The seam a platform implements once (`WindowsBackend`, `xcap` + `enigo`)
/// and a test stands in for (`FakeBackend`, this module's tests).
pub trait ComputerBackend: Send + Sync {
    /// Raw RGBA8 pixels, row major, top to bottom, plus width and height.
    fn screenshot(&self) -> Result<(Vec<u8>, u32, u32), String>;
    /// The title of whatever window currently has focus, or `None` when it
    /// cannot be determined.
    fn foreground_window_title(&self) -> Option<String>;
    fn click(&self, x: i32, y: i32, button: MouseButton, count: u32) -> Result<(), String>;
    fn drag(&self, from: (i32, i32), to: (i32, i32)) -> Result<(), String>;
    fn move_mouse(&self, x: i32, y: i32) -> Result<(), String>;
    fn scroll(&self, direction: ScrollDirection, amount: i32) -> Result<(), String>;
    fn type_text(&self, text: &str) -> Result<(), String>;
    fn key(&self, chord: &str) -> Result<(), String>;
}

/// The new width, height and scale factor a screenshot of `w`x`h` gets
/// before it enters a tool result: unchanged (scale `1.0`) when its longest
/// side is already at or under `max_side`, otherwise scaled down so the
/// longest side lands exactly on `max_side`. A caller maps a model-given
/// coordinate back to the real screen by dividing by this scale.
pub fn downscale_dims(w: u32, h: u32, max_side: u32) -> (u32, u32, f64) {
    let longest = w.max(h);
    if longest == 0 || longest <= max_side {
        return (w, h, 1.0);
    }
    let scale = f64::from(max_side) / f64::from(longest);
    let new_w = ((f64::from(w) * scale).round() as u32).max(1);
    let new_h = ((f64::from(h) * scale).round() as u32).max(1);
    (new_w, new_h, scale)
}

/// Crops an RGBA8 buffer to the rectangle `[x0, y0, x1, y1)`, clamped to the
/// image bounds. `x1 <= x0` or `y1 <= y0` (after clamping) yields an empty
/// image rather than an error: `zoom` on a degenerate region is a caller
/// mistake, not this module's business to refuse.
pub fn crop_raw(
    pixels: &[u8],
    w: u32,
    h: u32,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
) -> (Vec<u8>, u32, u32) {
    let x0 = x0.min(w);
    let y0 = y0.min(h);
    let x1 = x1.min(w).max(x0);
    let y1 = y1.min(h).max(y0);
    let cw = x1 - x0;
    let ch = y1 - y0;
    let mut out = Vec::with_capacity((cw * ch * 4) as usize);
    for row in y0..y1 {
        let start = ((row * w + x0) * 4) as usize;
        let end = start + (cw * 4) as usize;
        out.extend_from_slice(&pixels[start..end]);
    }
    (out, cw, ch)
}

/// Nearest-neighbour resize of an RGBA8 buffer: enough fidelity for a
/// screenshot going to a model, at a fraction of the code a real filter
/// needs, and with no dependency on an image crate this crate does not
/// otherwise carry.
pub fn downscale_raw(pixels: &[u8], w: u32, h: u32, new_w: u32, new_h: u32) -> Vec<u8> {
    if w == new_w && h == new_h {
        return pixels.to_vec();
    }
    let mut out = Vec::with_capacity((new_w * new_h * 4) as usize);
    for ny in 0..new_h {
        let sy = (ny * h) / new_h.max(1);
        for nx in 0..new_w {
            let sx = (nx * w) / new_w.max(1);
            let idx = ((sy * w + sx) * 4) as usize;
            out.extend_from_slice(&pixels[idx..idx + 4]);
        }
    }
    out
}

/// The standard base64 alphabet with `=` padding (RFC 4648 section 4): the
/// shape the Anthropic API's `source.data` field needs, and the one thing
/// this module would otherwise reach for a crate to get.
pub fn base64_encode(data: &[u8]) -> String {
    const CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(CHARS[((n >> 18) & 0x3F) as usize] as char);
        out.push(CHARS[((n >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            CHARS[((n >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            CHARS[(n & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// The table-based CRC-32 (IEEE 802.3) every PNG chunk is trailed with.
fn crc32(bytes: &[u8]) -> u32 {
    fn table_entry(mut n: u32) -> u32 {
        for _ in 0..8 {
            n = if n & 1 != 0 {
                0xEDB8_8320 ^ (n >> 1)
            } else {
                n >> 1
            };
        }
        n
    }
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
        crc = table_entry(idx as u32) ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

/// The zlib trailer's checksum (RFC 1950), over the uncompressed stream.
fn adler32(bytes: &[u8]) -> u32 {
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in bytes {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let mut body = Vec::with_capacity(4 + data.len());
    body.extend_from_slice(kind);
    body.extend_from_slice(data);
    out.extend_from_slice(&body);
    out.extend_from_slice(&crc32(&body).to_be_bytes());
}

/// A stored (uncompressed) zlib stream around `data`: a 2 byte header, one
/// or more stored deflate blocks of at most 65535 bytes each, and the
/// Adler-32 trailer. Valid deflate, just not compressed, which for a
/// screenshot already downscaled to the model's limit costs nothing this
/// module needs to care about.
fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 65535 * 5 + 8);
    out.extend_from_slice(&[0x78, 0x01]);
    if data.is_empty() {
        out.push(1);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    } else {
        let mut offset = 0;
        while offset < data.len() {
            let end = (offset + 65535).min(data.len());
            let is_last = end == data.len();
            out.push(u8::from(is_last));
            let len = (end - offset) as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(&data[offset..end]);
            offset = end;
        }
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

/// Encodes an RGBA8 buffer as a PNG: signature, `IHDR` (8 bit, colour type 6
/// = RGBA), one `IDAT` holding a stored zlib stream of the filtered
/// scanlines (filter type 0, "none", on every row), and `IEND`.
pub fn encode_png(pixels: &[u8], w: u32, h: u32) -> Vec<u8> {
    let mut filtered = Vec::with_capacity((h * (1 + w * 4)) as usize);
    let stride = (w * 4) as usize;
    for row in 0..h as usize {
        filtered.push(0); // filter type: none
        filtered.extend_from_slice(&pixels[row * stride..row * stride + stride]);
    }

    let mut out = Vec::with_capacity(filtered.len() + 64);
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    png_chunk(&mut out, b"IHDR", &ihdr);

    png_chunk(&mut out, b"IDAT", &zlib_stored(&filtered));
    png_chunk(&mut out, b"IEND", &[]);
    out
}

/// Reads back `IHDR`'s width and height, the one piece of `encode_png`'s
/// output this crate ever needs to check without a real PNG decoder.
#[cfg(test)]
fn read_ihdr_dims(png: &[u8]) -> Option<(u32, u32)> {
    if png.len() < 24 || png[12..16] != *b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes(png[16..20].try_into().ok()?);
    let h = u32::from_be_bytes(png[20..24].try_into().ok()?);
    Some((w, h))
}

fn image_block(pixels: &[u8], w: u32, h: u32) -> Value {
    let png = encode_png(pixels, w, h);
    json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": "image/png",
            "data": base64_encode(&png),
        }
    })
}

/// A screenshot or a zoom's result: the image block plus one text line
/// naming the real display size and the scale a coordinate needs to be
/// divided by to land back on the real screen.
fn screenshot_result(disp_w: u32, disp_h: u32, pixels: Vec<u8>, w: u32, h: u32) -> Value {
    let (new_w, new_h, scale) = downscale_dims(w, h, MAX_IMAGE_SIDE);
    let (final_pixels, final_w, final_h) = if scale == 1.0 {
        (pixels, w, h)
    } else {
        (downscale_raw(&pixels, w, h, new_w, new_h), new_w, new_h)
    };
    json!([
        {
            "type": "text",
            "text": format!(
                "display {disp_w}x{disp_h}, screenshot {final_w}x{final_h} (scale {scale:.6})"
            ),
        },
        image_block(&final_pixels, final_w, final_h),
    ])
}

fn coordinate(args: &Value, key: &str) -> Option<(i32, i32)> {
    let arr = args.get(key)?.as_array()?;
    let x = arr.first()?.as_i64()? as i32;
    let y = arr.get(1)?.as_i64()? as i32;
    Some((x, y))
}

/// `docs/omnix.md` 4.16: one lock file names the session holding the
/// computer; a second session is `Denied`, never queued.
pub struct ComputerTools {
    backend: Box<dyn ComputerBackend>,
    /// A lower-cased window title substring mapped to the tier it grants.
    apps: Vec<(String, Tier)>,
    session_id: String,
    lock_path: PathBuf,
    held: Mutex<bool>,
    next_id: AtomicU64,
}

impl ComputerTools {
    pub fn new(
        backend: Box<dyn ComputerBackend>,
        apps: impl IntoIterator<Item = (String, Tier)>,
        session_id: impl Into<String>,
        lock_path: impl Into<PathBuf>,
    ) -> ComputerTools {
        ComputerTools {
            backend,
            apps: apps
                .into_iter()
                .map(|(title, tier)| (title.to_lowercase(), tier))
                .collect(),
            session_id: session_id.into(),
            lock_path: lock_path.into(),
            held: Mutex::new(false),
            next_id: AtomicU64::new(1),
        }
    }

    /// `None` when `enabled` is false (`[computer] enabled = false`,
    /// `apps/omnix/src/config.rs`): the caller's `Combined` wiring then
    /// leaves the tool out of the session's handler entirely, so it is
    /// absent from `specs()`, not merely refused on call.
    pub fn maybe_new(
        enabled: bool,
        backend: Box<dyn ComputerBackend>,
        apps: impl IntoIterator<Item = (String, Tier)>,
        session_id: impl Into<String>,
        lock_path: impl Into<PathBuf>,
    ) -> Option<ComputerTools> {
        if !enabled {
            return None;
        }
        Some(ComputerTools::new(backend, apps, session_id, lock_path))
    }

    /// The tier the foreground window earns, or `None` when it matches no
    /// configured app: "a window that matches no configured app is
    /// `Proposed` for everything" (`docs/omnix.md` 4.16).
    fn foreground_tier(&self) -> Option<Tier> {
        let title = self.backend.foreground_window_title()?.to_lowercase();
        self.apps
            .iter()
            .find(|(substr, _)| title.contains(substr.as_str()))
            .map(|(_, tier)| *tier)
    }

    fn new_proposal_id(&self, action: Action) -> String {
        let n = self.next_id.fetch_add(1, Ordering::Relaxed);
        format!("computer-{}-{n}", action.name())
    }

    /// Claims the lock for this session on first use; a no-op once this
    /// instance already holds it. `Err` names the session already holding
    /// it: a second session gets `Denied` with a message naming the holder.
    fn try_acquire(&self) -> Result<(), String> {
        let mut held = self.held.lock().unwrap_or_else(|p| p.into_inner());
        if *held {
            return Ok(());
        }
        if let Some(dir) = self.lock_path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.lock_path)
        {
            Ok(mut f) => {
                use std::io::Write as _;
                let _ = f.write_all(self.session_id.as_bytes());
                *held = true;
                Ok(())
            }
            Err(_) => {
                let holder = std::fs::read_to_string(&self.lock_path).unwrap_or_default();
                if holder == self.session_id {
                    *held = true;
                    Ok(())
                } else {
                    Err(format!(
                        "the computer is held by session `{holder}`; only one session holds it at a time"
                    ))
                }
            }
        }
    }

    fn perform(&self, action: Action, args: &Value) -> ToolOutcome {
        match action {
            Action::Screenshot => match self.backend.screenshot() {
                Ok((pixels, w, h)) => ToolOutcome::Ok(screenshot_result(w, h, pixels, w, h)),
                Err(e) => ToolOutcome::Denied(e),
            },
            Action::Zoom => {
                let region = args.get("region").and_then(Value::as_array);
                let corners = region.and_then(|a| {
                    Some((
                        a.first()?.as_i64()? as i32,
                        a.get(1)?.as_i64()? as i32,
                        a.get(2)?.as_i64()? as i32,
                        a.get(3)?.as_i64()? as i32,
                    ))
                });
                let Some((x0, y0, x1, y1)) = corners else {
                    return ToolOutcome::Denied("`zoom` needs a `region` [x0, y0, x1, y1]".into());
                };
                match self.backend.screenshot() {
                    Ok((pixels, w, h)) => {
                        let (cropped, cw, ch) = crop_raw(
                            &pixels,
                            w,
                            h,
                            x0.max(0) as u32,
                            y0.max(0) as u32,
                            x1.max(0) as u32,
                            y1.max(0) as u32,
                        );
                        ToolOutcome::Ok(screenshot_result(w, h, cropped, cw, ch))
                    }
                    Err(e) => ToolOutcome::Denied(e),
                }
            }
            Action::LeftClick | Action::RightClick | Action::DoubleClick => {
                let Some((x, y)) = coordinate(args, "coordinate") else {
                    return ToolOutcome::Denied(format!(
                        "`{}` needs a `coordinate`",
                        action.name()
                    ));
                };
                let (button, count) = match action {
                    Action::LeftClick => (MouseButton::Left, 1),
                    Action::RightClick => (MouseButton::Right, 1),
                    Action::DoubleClick => (MouseButton::Left, 2),
                    _ => unreachable!(),
                };
                match self.backend.click(x, y, button, count) {
                    Ok(()) => ToolOutcome::Ok(json!({"clicked": [x, y]})),
                    Err(e) => ToolOutcome::Denied(e),
                }
            }
            Action::LeftClickDrag => {
                let (Some(from), Some(to)) = (
                    coordinate(args, "start_coordinate"),
                    coordinate(args, "coordinate"),
                ) else {
                    return ToolOutcome::Denied(
                        "`left_click_drag` needs `start_coordinate` and `coordinate`".into(),
                    );
                };
                match self.backend.drag(from, to) {
                    Ok(()) => ToolOutcome::Ok(json!({"dragged": {"from": from, "to": to}})),
                    Err(e) => ToolOutcome::Denied(e),
                }
            }
            Action::MouseMove => {
                let Some((x, y)) = coordinate(args, "coordinate") else {
                    return ToolOutcome::Denied("`mouse_move` needs a `coordinate`".into());
                };
                match self.backend.move_mouse(x, y) {
                    Ok(()) => ToolOutcome::Ok(json!({"moved_to": [x, y]})),
                    Err(e) => ToolOutcome::Denied(e),
                }
            }
            Action::Scroll => {
                if let Some((x, y)) = coordinate(args, "coordinate") {
                    let _ = self.backend.move_mouse(x, y);
                }
                let direction = match args.get("scroll_direction").and_then(Value::as_str) {
                    Some("up") => ScrollDirection::Up,
                    Some("down") => ScrollDirection::Down,
                    Some("left") => ScrollDirection::Left,
                    Some("right") => ScrollDirection::Right,
                    _ => return ToolOutcome::Denied("`scroll` needs a `scroll_direction`".into()),
                };
                let amount = args
                    .get("scroll_amount")
                    .and_then(Value::as_i64)
                    .unwrap_or(1) as i32;
                match self.backend.scroll(direction, amount) {
                    Ok(()) => ToolOutcome::Ok(json!({"scrolled": true})),
                    Err(e) => ToolOutcome::Denied(e),
                }
            }
            Action::Type => {
                let Some(text) = args.get("text").and_then(Value::as_str) else {
                    return ToolOutcome::Denied("`type` needs `text`".into());
                };
                match self.backend.type_text(text) {
                    Ok(()) => ToolOutcome::Ok(json!({"typed": text.len()})),
                    Err(e) => ToolOutcome::Denied(e),
                }
            }
            Action::Key => {
                let Some(chord) = args.get("text").and_then(Value::as_str) else {
                    return ToolOutcome::Denied(
                        "`key` needs `text` (the chord, e.g. `ctrl+c`)".into(),
                    );
                };
                match self.backend.key(chord) {
                    Ok(()) => ToolOutcome::Ok(json!({"pressed": chord})),
                    Err(e) => ToolOutcome::Denied(e),
                }
            }
            Action::Wait => {
                // Capped: a model asking to wait an hour is a model that needs a human, not
                // a longer sleep.
                let secs = args
                    .get("duration")
                    .and_then(Value::as_f64)
                    .unwrap_or(1.0)
                    .clamp(0.0, 10.0);
                std::thread::sleep(std::time::Duration::from_secs_f64(secs));
                ToolOutcome::Ok(json!({"waited_secs": secs}))
            }
        }
    }
}

impl Drop for ComputerTools {
    fn drop(&mut self) {
        let held = self.held.lock().unwrap_or_else(|p| p.into_inner());
        if *held && std::fs::read_to_string(&self.lock_path).is_ok_and(|s| s == self.session_id) {
            let _ = std::fs::remove_file(&self.lock_path);
        }
    }
}

impl ToolHandler for ComputerTools {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "computer".into(),
            description: "Screenshot, click, type and key the shared desktop, one action per call. Off tier for the foreground window parks the run for a human.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["screenshot", "left_click", "right_click", "double_click", "left_click_drag", "mouse_move", "scroll", "type", "key", "wait", "zoom"],
                    },
                    "coordinate": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2},
                    "start_coordinate": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2},
                    "region": {"type": "array", "items": {"type": "integer"}, "minItems": 4, "maxItems": 4},
                    "text": {"type": "string"},
                    "scroll_direction": {"type": "string", "enum": ["up", "down", "left", "right"]},
                    "scroll_amount": {"type": "integer"},
                    "duration": {"type": "number"},
                },
                "required": ["action"],
            }),
            strict: false,
            parallel_safe: false,
        }]
    }

    fn call(&self, name: &str, args: &Value) -> ToolOutcome {
        if name != "computer" {
            return ToolOutcome::Denied(format!("unknown tool `{name}`"));
        }
        let Some(action_str) = args.get("action").and_then(Value::as_str) else {
            return ToolOutcome::Denied("`computer` needs an `action`".into());
        };
        let Some(action) = Action::parse(action_str) else {
            return ToolOutcome::Denied(format!("unknown computer action `{action_str}`"));
        };
        let allowed = self
            .foreground_tier()
            .is_some_and(|tier| tier >= action.min_tier());
        if !allowed {
            return ToolOutcome::Proposed(self.new_proposal_id(action));
        }
        if let Err(reason) = self.try_acquire() {
            return ToolOutcome::Denied(reason);
        }
        self.perform(action, args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// A backend with a fixed foreground title and a canned screenshot, for
    /// every test in this module: no display, no input device, deterministic.
    struct FakeBackend {
        title: Mutex<Option<String>>,
        pixels: Vec<u8>,
        w: u32,
        h: u32,
        calls: AtomicUsize,
    }

    impl FakeBackend {
        fn new(title: &str, w: u32, h: u32) -> FakeBackend {
            // A distinct colour per pixel column so a crop test can tell
            // which columns survived.
            let mut pixels = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    pixels.extend_from_slice(&[(x % 256) as u8, (y % 256) as u8, 0, 255]);
                }
            }
            FakeBackend {
                title: Mutex::new(Some(title.to_string())),
                pixels,
                w,
                h,
                calls: AtomicUsize::new(0),
            }
        }
    }

    impl ComputerBackend for FakeBackend {
        fn screenshot(&self) -> Result<(Vec<u8>, u32, u32), String> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok((self.pixels.clone(), self.w, self.h))
        }
        fn foreground_window_title(&self) -> Option<String> {
            self.title.lock().unwrap().clone()
        }
        fn click(&self, _x: i32, _y: i32, _button: MouseButton, _count: u32) -> Result<(), String> {
            Ok(())
        }
        fn drag(&self, _from: (i32, i32), _to: (i32, i32)) -> Result<(), String> {
            Ok(())
        }
        fn move_mouse(&self, _x: i32, _y: i32) -> Result<(), String> {
            Ok(())
        }
        fn scroll(&self, _direction: ScrollDirection, _amount: i32) -> Result<(), String> {
            Ok(())
        }
        fn type_text(&self, _text: &str) -> Result<(), String> {
            Ok(())
        }
        fn key(&self, _chord: &str) -> Result<(), String> {
            Ok(())
        }
    }

    fn tools(title: &str, tier: Tier, session_id: &str, lock_path: PathBuf) -> ComputerTools {
        ComputerTools::new(
            Box::new(FakeBackend::new(title, 100, 80)),
            [("notepad".to_string(), tier)],
            session_id,
            lock_path,
        )
    }

    fn lock_path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "omnix-computer-lock-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    // --- the tier table: every action against every tier ---

    #[test]
    fn view_only_allows_exactly_screenshot_zoom_wait_and_mouse_move() {
        let allowed: Vec<Action> = ALL_ACTIONS
            .into_iter()
            .filter(|a| Tier::ViewOnly >= a.min_tier())
            .collect();
        assert_eq!(allowed.len(), 4);
        for a in [
            Action::Screenshot,
            Action::Zoom,
            Action::Wait,
            Action::MouseMove,
        ] {
            assert!(allowed.contains(&a), "{a:?} should be view-only");
        }
        for a in [
            Action::LeftClick,
            Action::RightClick,
            Action::DoubleClick,
            Action::LeftClickDrag,
            Action::Scroll,
            Action::Type,
            Action::Key,
        ] {
            assert!(
                !allowed.contains(&a),
                "{a:?} should need more than view-only"
            );
        }
    }

    #[test]
    fn click_only_adds_the_clicks_scroll_and_drag_but_not_type_or_key() {
        let allowed: Vec<Action> = ALL_ACTIONS
            .into_iter()
            .filter(|a| Tier::ClickOnly >= a.min_tier())
            .collect();
        for a in [
            Action::Screenshot,
            Action::Zoom,
            Action::Wait,
            Action::MouseMove,
            Action::LeftClick,
            Action::RightClick,
            Action::DoubleClick,
            Action::LeftClickDrag,
            Action::Scroll,
        ] {
            assert!(
                allowed.contains(&a),
                "{a:?} should be allowed at click-only"
            );
        }
        for a in [Action::Type, Action::Key] {
            assert!(!allowed.contains(&a), "{a:?} should still need full");
        }
    }

    #[test]
    fn full_allows_every_action() {
        for a in ALL_ACTIONS {
            assert!(
                Tier::Full >= a.min_tier(),
                "{a:?} should be allowed at full"
            );
        }
    }

    #[test]
    fn an_action_above_the_tier_parks_the_run() {
        let t = tools("notepad.exe", Tier::ViewOnly, "s1", lock_path());
        assert!(matches!(
            t.call(
                "computer",
                &json!({"action": "left_click", "coordinate": [1, 1]})
            ),
            ToolOutcome::Proposed(_)
        ));
        assert!(matches!(
            t.call("computer", &json!({"action": "screenshot"})),
            ToolOutcome::Ok(_)
        ));
    }

    #[test]
    fn a_window_matching_no_configured_app_parks_every_action() {
        let t = tools("some other app", Tier::Full, "s1", lock_path());
        assert!(matches!(
            t.call("computer", &json!({"action": "screenshot"})),
            ToolOutcome::Proposed(_)
        ));
    }

    // --- the downscale math ---

    #[test]
    fn an_image_already_under_the_limit_is_left_alone() {
        assert_eq!(downscale_dims(800, 600, 1568), (800, 600, 1.0));
    }

    #[test]
    fn an_oversized_image_is_scaled_so_the_longest_side_hits_the_limit() {
        let (w, h, scale) = downscale_dims(3840, 2160, 1568);
        assert_eq!(w, 1568);
        assert_eq!(h, 882);
        assert!((scale - 1568.0 / 3840.0).abs() < 1e-9);
    }

    #[test]
    fn downscale_raw_shrinks_a_buffer_to_the_requested_dimensions() {
        let backend = FakeBackend::new("x", 4, 4);
        let out = downscale_raw(&backend.pixels, 4, 4, 2, 2);
        assert_eq!(out.len(), (2 * 2 * 4) as usize);
    }

    // --- the crop ---

    #[test]
    fn crop_raw_keeps_only_the_requested_rectangle() {
        let backend = FakeBackend::new("x", 10, 10);
        let (cropped, cw, ch) = crop_raw(&backend.pixels, 10, 10, 2, 3, 5, 6);
        assert_eq!((cw, ch), (3, 3));
        // Pixel (0,0) of the crop is source pixel (2,3): column 2, row 3.
        assert_eq!(&cropped[0..4], &[2, 3, 0, 255]);
    }

    #[test]
    fn crop_raw_clamps_a_region_that_runs_past_the_edge() {
        let backend = FakeBackend::new("x", 10, 10);
        let (_cropped, cw, ch) = crop_raw(&backend.pixels, 10, 10, 8, 8, 50, 50);
        assert_eq!((cw, ch), (2, 2));
    }

    #[test]
    fn zoom_returns_an_image_block_sized_to_the_cropped_region() {
        let t = tools("notepad.exe", Tier::ViewOnly, "s1", lock_path());
        let ToolOutcome::Ok(v) = t.call(
            "computer",
            &json!({"action": "zoom", "region": [0, 0, 10, 10]}),
        ) else {
            panic!("zoom should be allowed at view-only");
        };
        let png = v[1]["source"]["data"].as_str().unwrap();
        let bytes = base64_decode_for_test(png);
        assert_eq!(read_ihdr_dims(&bytes), Some((10, 10)));
    }

    /// A tiny standard-base64 decoder, used only by this module's own tests
    /// to check what `base64_encode` produced; the library never needs to
    /// decode base64 itself.
    fn base64_decode_for_test(s: &str) -> Vec<u8> {
        fn val(c: u8) -> u32 {
            match c {
                b'A'..=b'Z' => u32::from(c - b'A'),
                b'a'..=b'z' => u32::from(c - b'a') + 26,
                b'0'..=b'9' => u32::from(c - b'0') + 52,
                b'+' => 62,
                b'/' => 63,
                _ => 0,
            }
        }
        let clean: Vec<u8> = s.bytes().filter(|&b| b != b'=').collect();
        let pad = s.bytes().filter(|&b| b == b'=').count();
        let mut out = Vec::new();
        for chunk in clean.chunks(4) {
            let n = chunk.iter().fold(0u32, |acc, &c| (acc << 6) | val(c));
            let n = n << (6 * (4 - chunk.len()));
            out.push((n >> 16) as u8);
            if chunk.len() > 2 {
                out.push((n >> 8) as u8);
            }
            if chunk.len() > 3 {
                out.push(n as u8);
            }
        }
        let _ = pad;
        out
    }

    // --- base64 and PNG encoding ---

    #[test]
    fn base64_encode_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"Man"), "TWFu");
    }

    #[test]
    fn encode_png_round_trips_its_own_dimensions() {
        let backend = FakeBackend::new("x", 6, 4);
        let png = encode_png(&backend.pixels, 6, 4);
        assert_eq!(&png[0..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
        assert_eq!(read_ihdr_dims(&png), Some((6, 4)));
    }

    // --- the screenshot action end to end ---

    #[test]
    fn screenshot_reports_the_real_display_size_in_its_text_line() {
        let t = tools("notepad.exe", Tier::ViewOnly, "s1", lock_path());
        let ToolOutcome::Ok(v) = t.call("computer", &json!({"action": "screenshot"})) else {
            panic!("screenshot should be allowed at view-only");
        };
        let text = v[0]["text"].as_str().unwrap();
        assert!(text.contains("100x80"), "{text}");
    }

    // --- the lock: two sessions ---

    #[test]
    fn a_second_session_is_denied_while_the_first_holds_the_computer() {
        let path = lock_path();
        let a = tools("notepad.exe", Tier::ViewOnly, "session-a", path.clone());
        let b = tools("notepad.exe", Tier::ViewOnly, "session-b", path.clone());

        assert!(matches!(
            a.call("computer", &json!({"action": "screenshot"})),
            ToolOutcome::Ok(_)
        ));
        match b.call("computer", &json!({"action": "screenshot"})) {
            ToolOutcome::Denied(msg) => assert!(msg.contains("session-a"), "{msg}"),
            other => panic!("expected Denied naming the holder, got {other:?}"),
        }
        // The same session that already holds it keeps working.
        assert!(matches!(
            a.call("computer", &json!({"action": "screenshot"})),
            ToolOutcome::Ok(_)
        ));

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn dropping_the_holder_releases_the_lock_for_the_next_session() {
        let path = lock_path();
        {
            let a = tools("notepad.exe", Tier::ViewOnly, "session-a", path.clone());
            assert!(matches!(
                a.call("computer", &json!({"action": "screenshot"})),
                ToolOutcome::Ok(_)
            ));
        }
        assert!(
            !path.exists(),
            "the lock file should be gone once the holder drops"
        );
        let b = tools("notepad.exe", Tier::ViewOnly, "session-b", path.clone());
        assert!(matches!(
            b.call("computer", &json!({"action": "screenshot"})),
            ToolOutcome::Ok(_)
        ));
        std::fs::remove_file(&path).ok();
    }

    // --- the disabled case: no spec at all ---

    #[test]
    fn maybe_new_returns_none_when_disabled_so_no_spec_is_ever_offered() {
        let built = ComputerTools::maybe_new(
            false,
            Box::new(FakeBackend::new("notepad.exe", 10, 10)),
            [("notepad".to_string(), Tier::Full)],
            "s1",
            lock_path(),
        );
        assert!(built.is_none());
    }

    #[test]
    fn maybe_new_builds_a_working_handler_when_enabled() {
        let built = ComputerTools::maybe_new(
            true,
            Box::new(FakeBackend::new("notepad.exe", 10, 10)),
            [("notepad".to_string(), Tier::Full)],
            "s1",
            lock_path(),
        );
        let t = built.expect("enabled should build a handler");
        assert_eq!(t.specs().len(), 1);
        assert_eq!(t.specs()[0].name, "computer");
    }
}

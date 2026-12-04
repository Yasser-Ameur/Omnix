// The mascot overlay window's whole script: listens for `omnix://mascot`
// (emitted from `events.rs::forward`, the same place that drives the tray
// tooltip) and draws that state's sprite frame for the newest session, plus
// its bubble text. `mascot.rs` (`PetState`, `bubble`) is the one state
// source; this file only knows the strip filenames build.rs copied to
// `ui/pet/<skin>/<state>.png` and the column math `omnix::mascot::frame`
// also uses (8 frames, 8 frames a second), so the panel and the terminal
// spinner agree on how fast the pet moves.
//
// There is no dev mode for this window: it only exists inside the Tauri app,
// so every call below assumes `window.__TAURI__` is present.

const FRAME_COUNT = 8;
const FRAMES_PER_SECOND = 8;
const SPRITE_SIZE = 64;
// Done falls back to idle after this long, the same hold `mascot.rs` keeps
// (`DONE_HOLD`), so the terminal's `/pet` line and this panel agree.
const DONE_HOLD_MS = 2000;

// DESIGN.md `## Motion`: under reduced motion the pet freezes on frame 0.
// `matchMedia` is absent from the test page's bare document, hence the guard.
function reducedMotion() {
  return typeof matchMedia === "function" && matchMedia("(prefers-reduced-motion: reduce)").matches;
}

// `overlay.html` always has these three elements, but `overlay.test.html`
// (the tint formula's own test page) imports this module for its exported
// pure functions alone and has none of them, so every lookup here is
// optional rather than a top level crash on import.
const canvas = document.getElementById("sprite");
const glyphEl = document.getElementById("glyph");
const bubbleEl = document.getElementById("bubble");
const ctx = canvas ? canvas.getContext("2d") : null;

const imageCache = new Map();
let skin = { palette: "#e0a63a", accessory: null };
let current = { state: "idle", since: performance.now() };

function loadImage(path) {
  if (imageCache.has(path)) return imageCache.get(path);
  const promise = new Promise((resolve) => {
    const img = new Image();
    img.onload = () => resolve(img);
    img.onerror = () => resolve(null);
    img.src = path;
  });
  imageCache.set(path, promise);
  return promise;
}

// The sheet is grey ink on a transparent ground (assets/pet/README.md's
// "Palette"): a pixel's own darkness IS the amount of ink drawn there, not
// a brightness the tint should preserve. So the formula is: output colour
// = the skin palette hex at full strength; output alpha = source alpha *
// (1 - lightness), where lightness is the grey value over 255. A pure
// black source pixel (lightness 0) paints the palette at full strength; a
// light grey shading pixel fades toward whatever is behind it (the panel's
// dark ground), so shading still reads without ever muddying the hue with
// the ground colour a multiply-by-brightness tint would. `error`
// always tints to the danger token whatever the skin, the one rule
// mascot.rs's `colour` names as sticky ("error keeps its danger tone
// whatever the skin").
export function tint(imageData, hex) {
  const { r: tr, g: tg, b: tb } = hexToRgb(hex);
  const data = imageData.data;
  for (let i = 0; i < data.length; i += 4) {
    const alpha = data[i + 3];
    if (alpha === 0) continue;
    const lightness = data[i] / 255;
    data[i] = tr;
    data[i + 1] = tg;
    data[i + 2] = tb;
    data[i + 3] = Math.round(alpha * (1 - lightness));
  }
  return imageData;
}

export function hexToRgb(hex) {
  const clean = hex.replace("#", "");
  const full = clean.length === 3 ? clean.split("").map((c) => c + c).join("") : clean;
  const n = Number.parseInt(full, 16);
  return { r: (n >> 16) & 255, g: (n >> 8) & 255, b: n & 255 };
}

function dangerColour() {
  const value = getComputedStyle(document.documentElement).getPropertyValue("--danger").trim();
  return value || "#c43a2f";
}

// Each state's strip is tinted once (the
// accessory composited on it) and kept, keyed by the state, its colour
// and the accessory; a frame is one `drawImage` out of it.
const strips = new Map();
function stripFor(state) {
  const colour = state === "error" ? dangerColour() : skin.palette;
  const accessory = skin.accessory && skin.accessory !== "none" ? skin.accessory : null;
  const key = `${state} ${colour} ${accessory}`;
  if (!strips.has(key)) strips.set(key, tintedStrip(state, colour, accessory));
  return strips.get(key);
}

async function tintedStrip(state, colour, accessory) {
  const base = await loadImage(`pet/rail/${state}.png`);
  if (!base) return null;
  const strip = document.createElement("canvas");
  strip.width = SPRITE_SIZE * FRAME_COUNT;
  strip.height = SPRITE_SIZE;
  const stripCtx = strip.getContext("2d", { willReadFrequently: true });
  stripCtx.drawImage(base, 0, 0);
  stripCtx.putImageData(tint(stripCtx.getImageData(0, 0, strip.width, strip.height), colour), 0, 0);
  // The accessory cell is composited untinted, on top of the tinted base
  // (composite the accessory cell on top untinted).
  const extra = accessory ? await loadImage(`pet/rail-${accessory}/${state}.png`) : null;
  if (extra) stripCtx.drawImage(extra, 0, 0);
  return strip;
}

// The loop wakes at the next frame boundary (8 a second), draws only when
// the frame index moved, and stops while the panel is hidden; under
// reduced motion it draws frame 0 once and wakes only for done's hold.
let timer = null;
let loop = 0;
let shown = null;

async function drawFrame() {
  const run = ++loop;
  timer = null;
  if (document.hidden) return;
  let elapsed = performance.now() - current.since;
  if (current.state === "done" && elapsed >= DONE_HOLD_MS) {
    current = { state: "idle", since: performance.now() };
    elapsed = 0;
    if (bubbleEl) bubbleEl.textContent = "";
  }
  const still = reducedMotion();
  const frameMs = 1000 / FRAMES_PER_SECOND;
  const frameIndex = still ? 0 : Math.floor(elapsed / frameMs) % FRAME_COUNT;
  const { state } = current;
  const strip = await stripFor(state);
  if (run !== loop) return;
  const key = `${state} ${frameIndex} ${strip ? "strip" : "glyph"}`;
  if (key !== shown) {
    shown = key;
    if (!strip) {
      // No strip shipped (a shallow checkout with no assets/pet): fall
      // back to the terminal glyph rather than an empty panel.
      glyphEl.hidden = false;
      canvas.hidden = true;
    } else {
      canvas.hidden = false;
      glyphEl.hidden = true;
      ctx.clearRect(0, 0, SPRITE_SIZE, SPRITE_SIZE);
      ctx.drawImage(strip, frameIndex * SPRITE_SIZE, 0, SPRITE_SIZE, SPRITE_SIZE, 0, 0, SPRITE_SIZE, SPRITE_SIZE);
    }
  }
  const wait = still
    ? (state === "done" ? DONE_HOLD_MS - elapsed : null)
    : frameMs - (elapsed % frameMs);
  if (wait != null) timer = setTimeout(drawFrame, Math.max(1, wait));
}

function restartAnimation(state) {
  current = { state, since: performance.now() };
  shown = null;
  clearTimeout(timer);
  drawFrame();
}

function applyMascot({ state, bubble } = {}) {
  if (bubbleEl) bubbleEl.textContent = bubble ?? "";
  if (state && state !== current.state) restartAnimation(state);
}

if (typeof window.__TAURI__ !== "undefined") {
  window.__TAURI__.core.invoke("pet_skin").then((s) => {
    skin = s;
    restartAnimation(current.state);
  });
  // `omnix://mascot` comes only on a change, so once the listener stands
  // the panel asks for the state already true (`tray::mascot_state`); a
  // change while it loaded is never lost.
  window.__TAURI__.event
    .listen("omnix://mascot", (e) => applyMascot(e.payload))
    .then(() => window.__TAURI__.core.invoke("mascot_state"))
    .then(applyMascot);
  document.addEventListener("visibilitychange", () => {
    if (document.hidden) {
      clearTimeout(timer);
      timer = null;
    } else if (timer == null) {
      shown = null;
      drawFrame();
    }
  });
  restartAnimation(current.state);
}

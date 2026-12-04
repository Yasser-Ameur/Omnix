// The terminal pane (docs/omnix.md 4.10): a
// compact VT parser and DOM renderer with no vendored library (outside code is
// not copied in: this is not xterm.js, it
// is a from-scratch state machine sized to what a shell actually emits) plus
// the pty wiring over api.js's terminal* calls. `TerminalTab` owns one pty
// (one VT screen, one DOM grid); `TerminalPanel` owns the right column's
// pane chrome (title bar, tab strip, expand/close/+) and one `TerminalTab`
// per open tab, keyed by session so switching sessions hides one set of tabs
// and shows another's, rather than tearing pty state down.

import * as api from "./api.js";
import { isWide } from "./width.js";

const SCROLLBACK_MAX = 5000;
const TAB_STOP = 8;

// --- Cell / screen model ---

function blankCell(style) {
  return {
    ch: " ",
    wide: false,
    fg: style ? style.fg : null,
    bg: style ? style.bg : null,
    bold: style ? style.bold : false,
    dim: style ? style.dim : false,
    italic: style ? style.italic : false,
    underline: style ? style.underline : false,
    inverse: style ? style.inverse : false,
  };
}

function blankRow(cols, style) {
  const row = new Array(cols);
  for (let i = 0; i < cols; i += 1) row[i] = blankCell(style);
  return row;
}

// One screen buffer (the main screen, or the alternate screen a full screen
// program like `less` or `vim` swaps to): a grid of cells, a cursor, a
// scroll region and one saved-cursor slot (DECSC/DECRC and CSI s/u share it,
// same as a real terminal).
class Screen {
  constructor(cols, rows) {
    this.cols = cols;
    this.rows = rows;
    this.grid = [];
    for (let r = 0; r < rows; r += 1) this.grid.push(blankRow(cols));
    this.cursorRow = 0;
    this.cursorCol = 0;
    this.scrollTop = 0;
    this.scrollBottom = rows - 1;
    this.savedCursor = null;
  }

  resize(cols, rows, scrollbackSink) {
    // Grow/shrink width in place; grow height by appending blank rows,
    // shrink height by pushing the top rows into scrollback (the main
    // screen only: `scrollbackSink` is null for the alt screen, which
    // keeps no history, the same as a real terminal).
    for (const row of this.grid) {
      if (cols > row.length) {
        while (row.length < cols) row.push(blankCell());
      } else if (cols < row.length) {
        row.length = cols;
      }
    }
    if (rows < this.grid.length) {
      const overflow = this.grid.length - rows;
      if (this.cursorRow < rows) {
        // The cursor already fits the new, smaller viewport (the common
        // case: a pane resize, not output that actually filled the
        // screen): drop the extra rows off the bottom rather than treating
        // this like a scroll, so content already sitting at the top (the
        // very case a fresh pane's first resize hits, right after its own
        // banner) is never mistaken for scrollback.
        this.grid.length = rows;
      } else {
        const removed = this.grid.splice(0, overflow);
        if (scrollbackSink) scrollbackSink(removed);
        this.cursorRow -= overflow;
      }
    } else if (rows > this.grid.length) {
      while (this.grid.length < rows) this.grid.push(blankRow(cols));
    }
    this.cols = cols;
    this.rows = rows;
    this.scrollTop = 0;
    this.scrollBottom = rows - 1;
    this.cursorRow = Math.min(this.cursorRow, rows - 1);
    this.cursorCol = Math.min(this.cursorCol, cols - 1);
  }
}

// --- SGR (256/truecolor) ---

// xterm's own 256 color cube/ramp, the one part of SGR that needs computing
// rather than a fixed token: 0-15 read the 16 ANSI tokens
// (`css/tokens.css`'s `--term-0..15`), 16-231 a 6x6x6 color cube, 232-255 a
// 24 step greyscale ramp.
function ansi256(n) {
  if (n < 16) return `var(--term-${n})`;
  if (n < 232) {
    const i = n - 16;
    const levels = [0, 95, 135, 175, 215, 255];
    const r = levels[Math.floor(i / 36) % 6];
    const g = levels[Math.floor(i / 6) % 6];
    const b = levels[i % 6];
    return `rgb(${r},${g},${b})`;
  }
  const v = 8 + (n - 232) * 10;
  return `rgb(${v},${v},${v})`;
}

// --- The VT parser + terminal state ---

export class TerminalTab {
  // `onTitleChange({shell, cwd})`, `onBell()`, `onExit()` are optional.
  constructor(id, shell, cwd, callbacks = {}) {
    this.id = id;
    this.shell = shell;
    this.cwd = cwd;
    this.cb = callbacks;
    this.cols = 80;
    this.rows = 24;
    this.main = new Screen(this.cols, this.rows);
    this.alt = null;
    this.usingAlt = false;
    this.scrollback = [];
    this.scrollOffset = 0; // 0 = pinned to the live screen
    this.style = { fg: null, bg: null, bold: false, dim: false, italic: false, underline: false, inverse: false };
    this.bracketedPaste = false;
    this.applicationCursorKeys = false;
    // Parser state machine: "ground", "escape", "csi", "osc".
    this.state = "ground";
    this.params = [];
    this.paramBuf = "";
    this.intermediates = "";
    this.oscBuf = "";
    this.decoder = new TextDecoder("utf-8");
    this.pendingWide = null; // a wide cell half written, waiting for the second column
    this.el = buildScreenDom();
    this.dirty = new Set();
    this.renderScheduled = false;
    this.stopEvents = null;
    this.closed = false;
  }

  get screen() {
    return this.usingAlt ? this.alt : this.main;
  }

  // --- Feeding bytes in ---

  feedBytes(bytes) {
    const text = this.decoder.decode(bytes, { stream: true });
    this.feedString(text);
  }

  feedString(text) {
    for (const ch of text) this.feedChar(ch);
    this.scheduleRender();
  }

  feedChar(ch) {
    const code = ch.codePointAt(0);
    if (this.state === "ground") {
      if (code === 0x1b) {
        this.state = "escape";
        return;
      }
      this.groundChar(ch, code);
      return;
    }
    if (this.state === "escape") {
      this.escapeChar(ch, code);
      return;
    }
    if (this.state === "csi") {
      this.csiChar(ch, code);
      return;
    }
    if (this.state === "osc") {
      this.oscChar(ch, code);
      return;
    }
  }

  groundChar(ch, code) {
    switch (code) {
      case 0x07: // BEL
        (this.cb.onBell ?? (() => {}))();
        return;
      case 0x08: // BS
        this.moveCursor(0, -1);
        return;
      case 0x09: // TAB
        this.tab();
        return;
      case 0x0a: // LF
      case 0x0b:
      case 0x0c:
        this.lineFeed();
        return;
      case 0x0d: // CR
        this.screen.cursorCol = 0;
        return;
      default:
        if (code < 0x20) return; // other C0 controls: ignored
        this.printChar(ch, code);
    }
  }

  escapeChar(ch, code) {
    if (ch === "[") {
      this.state = "csi";
      this.params = [];
      this.paramBuf = "";
      this.intermediates = "";
      return;
    }
    if (ch === "]") {
      this.state = "osc";
      this.oscBuf = "";
      return;
    }
    if (ch === "7") {
      this.saveCursor();
      this.state = "ground";
      return;
    }
    if (ch === "8") {
      this.restoreCursor();
      this.state = "ground";
      return;
    }
    if (ch === "D") {
      this.index();
      this.state = "ground";
      return;
    }
    if (ch === "E") {
      this.screen.cursorCol = 0;
      this.index();
      this.state = "ground";
      return;
    }
    if (ch === "M") {
      this.reverseIndex();
      this.state = "ground";
      return;
    }
    // Any other single-character escape (character set selection, `c`
    // reset, etc.): consumed, no visible effect, back to ground.
    this.state = "ground";
  }

  csiChar(ch, code) {
    if (code >= 0x30 && code <= 0x3b) {
      // digits and `;`
      this.paramBuf += ch;
      return;
    }
    if (ch === "?" || ch === ">" || ch === "=" || ch === " ") {
      this.intermediates += ch;
      return;
    }
    // A final byte (letter): flush params and dispatch.
    if (this.paramBuf.length) this.params.push(this.paramBuf);
    this.paramBuf = "";
    this.dispatchCsi(ch);
    this.state = "ground";
  }

  oscChar(ch, code) {
    if (code === 0x07 || (code === 0x5c && this.oscBuf.endsWith("\u001b"))) {
      // BEL or ST (`ESC \`) ends the string.
      const body = code === 0x5c ? this.oscBuf.slice(0, -1) : this.oscBuf;
      this.dispatchOsc(body);
      this.state = "ground";
      return;
    }
    this.oscBuf += ch;
  }

  dispatchOsc(body) {
    // `0;<title>` / `2;<title>` (icon+window title / window title): the only
    // OSC a shell's own prompt setup typically sends, read for the tab's own
    // title bar. Everything else is consumed and ignored.
    const m = /^[02];(.*)$/.exec(body);
    if (m) (this.cb.onTitleChange ?? (() => {}))({ title: m[1] });
  }

  intParam(i, def) {
    const raw = this.params[i];
    if (raw === undefined || raw === "") return def;
    const n = Number.parseInt(raw, 10);
    return Number.isNaN(n) ? def : n;
  }

  dispatchCsi(final) {
    const priv = this.intermediates.includes("?");
    switch (final) {
      case "A":
        this.moveCursor(-this.intParam(0, 1), 0);
        return;
      case "B":
        this.moveCursor(this.intParam(0, 1), 0);
        return;
      case "C":
        this.moveCursor(0, this.intParam(0, 1));
        return;
      case "D":
        this.moveCursor(0, -this.intParam(0, 1));
        return;
      case "G": // CHA
        this.screen.cursorCol = clamp(this.intParam(0, 1) - 1, 0, this.screen.cols - 1);
        return;
      case "H":
      case "f": {
        const row = clamp(this.intParam(0, 1) - 1, 0, this.screen.rows - 1);
        const col = clamp(this.intParam(1, 1) - 1, 0, this.screen.cols - 1);
        this.screen.cursorRow = row;
        this.screen.cursorCol = col;
        return;
      }
      case "J":
        this.eraseInDisplay(this.intParam(0, 0));
        return;
      case "K":
        this.eraseInLine(this.intParam(0, 0));
        return;
      case "S": // scroll up (SU)
        this.scrollUp(this.intParam(0, 1));
        return;
      case "T": // scroll down (SD)
        this.scrollDown(this.intParam(0, 1));
        return;
      case "d": // VPA: cursor to row
        this.screen.cursorRow = clamp(this.intParam(0, 1) - 1, 0, this.screen.rows - 1);
        return;
      case "m":
        this.sgr();
        return;
      case "r": {
        const top = clamp(this.intParam(0, 1) - 1, 0, this.screen.rows - 1);
        const bottom = clamp(this.intParam(1, this.screen.rows) - 1, 0, this.screen.rows - 1);
        this.screen.scrollTop = Math.min(top, bottom);
        this.screen.scrollBottom = Math.max(top, bottom);
        this.screen.cursorRow = 0;
        this.screen.cursorCol = 0;
        return;
      }
      case "s":
        if (!priv) this.saveCursor();
        return;
      case "u":
        if (!priv) this.restoreCursor();
        return;
      case "h":
      case "l":
        this.setMode(priv, final === "h");
        return;
      case "n":
        // DSR: 6 is cursor position, the only report a shell's own prompt
        // (PSReadLine, zsh's own line editor) actually blocks on.
        if (this.intParam(0, 0) === 6) {
          const row = this.screen.cursorRow + 1;
          const col = this.screen.cursorCol + 1;
          this.sendRaw(`\u001b[${row};${col}R`);
        }
        return;
      default:
        return; // every other final byte: consumed, no visible effect
    }
  }

  setMode(priv, enable) {
    if (!priv) return;
    for (const raw of this.params.length ? this.params : [""]) {
      const n = Number.parseInt(raw, 10);
      if (n === 2004) this.bracketedPaste = enable;
      else if (n === 1) this.applicationCursorKeys = enable;
      else if (n === 1049 || n === 47 || n === 1047) this.setAltScreen(enable);
      else if (n === 25) this.cursorVisible = enable;
    }
  }

  setAltScreen(enable) {
    if (enable === this.usingAlt) return;
    if (enable) {
      this.alt = new Screen(this.cols, this.rows);
      this.usingAlt = true;
    } else {
      this.alt = null;
      this.usingAlt = false;
    }
    this.markAllDirty();
  }

  sgr() {
    const params = this.params.length ? this.params.map((p) => Number.parseInt(p, 10)) : [0];
    for (let i = 0; i < params.length; i += 1) {
      const n = params[i];
      if (n === 0 || Number.isNaN(n)) {
        this.style = { fg: null, bg: null, bold: false, dim: false, italic: false, underline: false, inverse: false };
      } else if (n === 1) this.style.bold = true;
      else if (n === 2) this.style.dim = true;
      else if (n === 3) this.style.italic = true;
      else if (n === 4) this.style.underline = true;
      else if (n === 7) this.style.inverse = true;
      else if (n === 22) {
        this.style.bold = false;
        this.style.dim = false;
      } else if (n === 23) this.style.italic = false;
      else if (n === 24) this.style.underline = false;
      else if (n === 27) this.style.inverse = false;
      else if (n === 39) this.style.fg = null;
      else if (n === 49) this.style.bg = null;
      else if (n >= 30 && n <= 37) this.style.fg = `var(--term-${n - 30})`;
      else if (n >= 90 && n <= 97) this.style.fg = `var(--term-${n - 90 + 8})`;
      else if (n >= 40 && n <= 47) this.style.bg = `var(--term-${n - 40})`;
      else if (n >= 100 && n <= 107) this.style.bg = `var(--term-${n - 100 + 8})`;
      else if (n === 38 || n === 48) {
        const mode = params[i + 1];
        if (mode === 5) {
          const color = ansi256(params[i + 2] ?? 0);
          if (n === 38) this.style.fg = color;
          else this.style.bg = color;
          i += 2;
        } else if (mode === 2) {
          const r = params[i + 2] ?? 0;
          const g = params[i + 3] ?? 0;
          const b = params[i + 4] ?? 0;
          const color = `rgb(${r},${g},${b})`;
          if (n === 38) this.style.fg = color;
          else this.style.bg = color;
          i += 4;
        }
      }
    }
  }

  printChar(ch, code) {
    const screen = this.screen;
    const wide = isWide(code);
    if (screen.cursorCol >= screen.cols) {
      screen.cursorCol = 0;
      this.lineFeed();
    }
    const row = screen.grid[screen.cursorRow];
    const cell = blankCell(this.style);
    cell.ch = ch;
    cell.wide = wide;
    row[screen.cursorCol] = cell;
    this.dirty.add(this.rowKey(screen.cursorRow));
    if (wide && screen.cursorCol + 1 < screen.cols) {
      row[screen.cursorCol + 1] = { ...blankCell(this.style), ch: "", wide: false };
    }
    screen.cursorCol += wide ? 2 : 1;
  }

  rowKey(row) {
    return this.usingAlt ? `alt:${row}` : `main:${row}`;
  }

  markAllDirty() {
    for (let r = 0; r < this.screen.rows; r += 1) this.dirty.add(this.rowKey(r));
  }

  moveCursor(dRow, dCol) {
    const screen = this.screen;
    this.dirty.add(this.rowKey(screen.cursorRow));
    screen.cursorRow = clamp(screen.cursorRow + dRow, 0, screen.rows - 1);
    screen.cursorCol = clamp(screen.cursorCol + dCol, 0, screen.cols - 1);
    this.dirty.add(this.rowKey(screen.cursorRow));
  }

  tab() {
    const screen = this.screen;
    const next = Math.min(screen.cols - 1, (Math.floor(screen.cursorCol / TAB_STOP) + 1) * TAB_STOP);
    screen.cursorCol = next;
  }

  lineFeed() {
    const screen = this.screen;
    if (screen.cursorRow === screen.scrollBottom) {
      this.scrollUp(1);
    } else if (screen.cursorRow < screen.rows - 1) {
      screen.cursorRow += 1;
    }
    this.markAllDirty();
  }

  index() {
    this.lineFeed();
  }

  reverseIndex() {
    const screen = this.screen;
    if (screen.cursorRow === screen.scrollTop) {
      screen.grid.splice(screen.scrollBottom, 1);
      screen.grid.splice(screen.scrollTop, 0, blankRow(screen.cols, this.style));
    } else {
      screen.cursorRow = Math.max(0, screen.cursorRow - 1);
    }
    this.markAllDirty();
  }

  scrollUp(n) {
    const screen = this.screen;
    for (let i = 0; i < n; i += 1) {
      const [removed] = screen.grid.splice(screen.scrollTop, 1);
      if (!this.usingAlt && screen.scrollTop === 0) {
        this.scrollback.push(removed);
        if (this.scrollback.length > SCROLLBACK_MAX) this.scrollback.shift();
      }
      screen.grid.splice(screen.scrollBottom, 0, blankRow(screen.cols, this.style));
    }
    this.markAllDirty();
  }

  scrollDown(n) {
    const screen = this.screen;
    for (let i = 0; i < n; i += 1) {
      screen.grid.splice(screen.scrollBottom, 1);
      screen.grid.splice(screen.scrollTop, 0, blankRow(screen.cols, this.style));
    }
    this.markAllDirty();
  }

  eraseInLine(mode) {
    const screen = this.screen;
    const row = screen.grid[screen.cursorRow];
    const start = mode === 1 || mode === 2 ? 0 : screen.cursorCol;
    const end = mode === 0 || mode === 2 ? screen.cols - 1 : screen.cursorCol;
    for (let c = start; c <= end; c += 1) row[c] = blankCell(this.style);
    this.dirty.add(this.rowKey(screen.cursorRow));
  }

  eraseInDisplay(mode) {
    const screen = this.screen;
    if (mode === 2 || mode === 3) {
      for (let r = 0; r < screen.rows; r += 1) screen.grid[r] = blankRow(screen.cols, this.style);
    } else if (mode === 0) {
      this.eraseInLine(0);
      for (let r = screen.cursorRow + 1; r < screen.rows; r += 1) screen.grid[r] = blankRow(screen.cols, this.style);
    } else if (mode === 1) {
      this.eraseInLine(1);
      for (let r = 0; r < screen.cursorRow; r += 1) screen.grid[r] = blankRow(screen.cols, this.style);
    }
    this.markAllDirty();
  }

  saveCursor() {
    const screen = this.screen;
    screen.savedCursor = { row: screen.cursorRow, col: screen.cursorCol, style: { ...this.style } };
  }

  restoreCursor() {
    const screen = this.screen;
    if (!screen.savedCursor) return;
    screen.cursorRow = screen.savedCursor.row;
    screen.cursorCol = screen.savedCursor.col;
    this.style = { ...screen.savedCursor.style };
  }

  // --- Resize ---

  resize(cols, rows) {
    if (cols === this.cols && rows === this.rows) return;
    this.main.resize(cols, rows, (removed) => {
      for (const r of removed) {
        this.scrollback.push(r);
        if (this.scrollback.length > SCROLLBACK_MAX) this.scrollback.shift();
      }
    });
    if (this.alt) this.alt.resize(cols, rows, null);
    this.cols = cols;
    this.rows = rows;
    this.markAllDirty();
    this.scheduleRender();
  }

  // --- Rendering ---

  scheduleRender() {
    if (this.renderScheduled) return;
    this.renderScheduled = true;
    requestAnimationFrame(() => {
      this.renderScheduled = false;
      this.render();
    });
  }

  render() {
    ensureRows(this.el, this.screen.rows);
    const prefix = this.usingAlt ? "alt:" : "main:";
    for (const key of this.dirty) {
      // A dirty key from before a shrinking resize, or from the screen
      // this tab is not currently showing (a `setAltScreen` swap marks the
      // new screen dirty but the old one's stale keys can still be in this
      // set): skip rather than index past the current grid.
      if (!key.startsWith(prefix)) continue;
      const row = Number.parseInt(key.slice(prefix.length), 10);
      const cells = this.screen.grid[row];
      const rowEl = this.el.children[row];
      if (!cells || !rowEl) continue;
      renderRow(rowEl, cells);
    }
    this.dirty.clear();
    positionCursor(this.el, this.screen.cursorRow, this.screen.cursorCol);
  }

  // --- Input ---

  // Chained onto `this.writeChain` (a promise, not a queue of bytes) so
  // keystrokes typed quickly in a row still reach the pty in the order they
  // were pressed: each is its own `POST .../input`, and two independent
  // fetches have no ordering guarantee against each other, only against
  // themselves once chained.
  sendRaw(text) {
    this.writeChain = (this.writeChain ?? Promise.resolve()).then(() =>
      api.terminalInput(this.id, b64encode(text)).catch(() => {}),
    );
  }

  sendKey(bytes) {
    this.writeChain = (this.writeChain ?? Promise.resolve()).then(() =>
      api.terminalInput(this.id, b64encodeBytes(bytes)).catch(() => {}),
    );
  }

  paste(text) {
    const body = this.bracketedPaste ? `\u001b[200~${text}\u001b[201~` : text;
    this.sendRaw(body);
  }

  // --- Lifecycle ---

  start() {
    this.stopEvents = api.openTerminalEvents(this.id, (event) => this.onEvent(event));
  }

  onEvent(event) {
    if (this.closed) return;
    if (event.type === "output") {
      const bytes = b64decode(event.data?.data ?? "");
      this.feedBytes(bytes);
    } else if (event.type === "closed") {
      this.closed = true;
      (this.cb.onExit ?? (() => {}))();
    } else if (event.type === "error") {
      this.closed = true;
      (this.cb.onExit ?? (() => {}))();
    }
  }

  destroy() {
    this.closed = true;
    if (this.stopEvents) this.stopEvents();
    api.terminalClose(this.id).catch(() => {});
  }
}

function clamp(v, min, max) {
  return Math.max(min, Math.min(max, v));
}

// --- base64 <-> bytes/strings (the wire format docs/omnix.md 4.10's terminal
// routes use; a UTF-8 safe pair, not the plain `btoa`/`atob` that corrupt
// anything past Latin-1) ---

export function b64encode(str) {
  return b64encodeBytes(new TextEncoder().encode(str));
}

export function b64encodeBytes(bytes) {
  let binary = "";
  for (let i = 0; i < bytes.length; i += 1) binary += String.fromCharCode(bytes[i]);
  return btoa(binary);
}

export function b64decode(b64) {
  const binary = atob(b64);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
  return bytes;
}

// --- DOM: the screen grid ---

function buildScreenDom() {
  const el = document.createElement("div");
  el.className = "term-screen";
  el.tabIndex = 0;
  el.setAttribute("role", "textbox");
  el.setAttribute("aria-label", "Terminal");
  const cursor = document.createElement("div");
  cursor.className = "term-cursor";
  el.appendChild(cursor);
  el._cursorEl = cursor;
  return el;
}

function ensureRows(el, count) {
  const existing = el.children.length - 1; // minus the cursor div
  for (let i = existing; i < count; i += 1) {
    const row = document.createElement("div");
    row.className = "term-row";
    el.insertBefore(row, el._cursorEl);
  }
  while (el.children.length - 1 > count) {
    el.removeChild(el.children[0]);
  }
}

function styleKey(cell) {
  return `${cell.fg}|${cell.bg}|${cell.bold}|${cell.dim}|${cell.italic}|${cell.underline}|${cell.inverse}`;
}

function applyRunStyle(span, cell) {
  let fg = cell.fg;
  let bg = cell.bg;
  if (cell.inverse) [fg, bg] = [bg ?? "var(--ground)", fg ?? "var(--ink)"];
  if (fg) span.style.color = fg;
  if (bg) span.style.background = bg;
  if (cell.bold) span.style.fontWeight = "600";
  if (cell.dim) span.style.opacity = "0.65";
  if (cell.italic) span.style.fontStyle = "italic";
  if (cell.underline) span.style.textDecoration = "underline";
}

function renderRow(rowEl, cells) {
  rowEl.innerHTML = "";
  let i = 0;
  while (i < cells.length) {
    const cell = cells[i];
    if (cell.ch === "" ) {
      i += 1;
      continue; // the trailing half of a wide glyph
    }
    const key = styleKey(cell);
    let text = cell.ch;
    let j = i + 1;
    while (j < cells.length && cells[j].ch !== "" && styleKey(cells[j]) === key) {
      text += cells[j].ch;
      j += 1;
    }
    const isDefault = key === "null|null|false|false|false|false|false";
    if (isDefault) {
      rowEl.appendChild(document.createTextNode(text));
    } else {
      const span = document.createElement("span");
      span.textContent = text;
      applyRunStyle(span, cell);
      rowEl.appendChild(span);
    }
    i = j;
  }
}

function positionCursor(el, row, col) {
  el._cursorEl.style.transform = `translate(calc(${col} * var(--term-cell-w)), calc(${row} * var(--term-cell-h)))`;
}

// --- The right column pane: tabs, title bar, expand/close/+ ---

export class TerminalPanel {
  // `onOpenChange(active)` mirrors `DiffPane`'s own callback shape
  // (rightcol.js already wires `onOpenChange`/`onDiffOpenChange` the same
  // way): fired whenever this pane's own "does the active session have an
  // open terminal" state flips, so header.js can fill the header's icon.
  constructor(el, callbacks = {}) {
    this.el = el;
    this.cb = callbacks;
    // sessionId -> { tabs: TerminalTab[], activeIndex: number }
    this.bySession = new Map();
    this.currentSessionId = null;
    this.expanded = false;
    this.build();
  }

  build() {
    this.el.className = "rightcol-panel terminal-panel";
    const header = document.createElement("div");
    header.className = "panel-header";
    const label = document.createElement("span");
    label.className = "panel-title terminal-title";
    header.appendChild(label);
    this.titleEl = label;

    const addBtn = smallIconButton("plus-small", "New terminal");
    addBtn.addEventListener("click", () => this.openNewTab());
    const expandBtn = smallIconButton("expand", "Expand the terminal pane");
    expandBtn.addEventListener("click", () => this.toggleExpand());
    this.expandBtn = expandBtn;
    const closeBtn = smallIconButton("close", "Close");
    closeBtn.addEventListener("click", () => (this.cb.onClose ?? (() => {}))());
    header.append(addBtn, expandBtn, closeBtn);

    this.tabStripEl = document.createElement("div");
    this.tabStripEl.className = "term-tab-strip";

    this.body = document.createElement("div");
    this.body.className = "panel-body term-body";
    this.emptyEl = document.createElement("div");
    this.emptyEl.className = "term-empty";
    this.emptyEl.textContent = "No terminal open for this session.";
    const openBtn = document.createElement("button");
    openBtn.type = "button";
    openBtn.className = "term-empty-open";
    openBtn.textContent = "Open a terminal";
    openBtn.addEventListener("click", () => this.openNewTab());
    this.emptyEl.appendChild(document.createElement("br"));
    this.emptyEl.appendChild(openBtn);

    this.body.append(this.emptyEl);
    this.el.append(header, this.tabStripEl, this.body);

    this.resizeObserver = new ResizeObserver(() => this.reflow());
    this.resizeObserver.observe(this.body);
  }

  toggleExpand() {
    this.expanded = !this.expanded;
    this.el.classList.toggle("term-expanded", this.expanded);
    const label = this.expanded ? "Restore the terminal pane" : "Expand the terminal pane";
    this.expandBtn.title = label;
    this.expandBtn.setAttribute("aria-label", label);
    this.reflow();
  }

  // Called from app.js's `selectSession` (the same place `rightcol.
  // setSessions`/`header.show` already run): switches which session's tab
  // set is visible, creating an empty (no tabs yet) set for a session seen
  // for the first time. Existing tabs for the previous session stay alive
  // in memory, unmounted from the DOM, so a background shell keeps running.
  setSession(sessionId, cwd) {
    if (this.currentSessionId === sessionId) {
      if (cwd) this.currentCwd = cwd;
      return;
    }
    for (const tab of this.activeTabs()) tab.el.remove();
    this.currentSessionId = sessionId;
    this.currentCwd = cwd ?? null;
    if (sessionId != null && !this.bySession.has(sessionId)) {
      this.bySession.set(sessionId, { tabs: [], activeIndex: -1 });
    }
    this.renderAll();
  }

  activeTabs() {
    const entry = this.currentSessionId != null ? this.bySession.get(this.currentSessionId) : null;
    return entry ? entry.tabs : [];
  }

  entry() {
    return this.bySession.get(this.currentSessionId);
  }

  async openNewTab() {
    if (this.currentSessionId == null) return;
    let opened;
    try {
      opened = await api.terminalOpen(this.currentSessionId);
    } catch (err) {
      console.error("terminal_open failed", err);
      return;
    }
    const tab = new TerminalTab(opened.id, opened.shell, opened.cwd, {
      onTitleChange: () => this.renderTabStrip(),
      onExit: () => this.closeTab(tab, true),
      onBell: () => {},
    });
    const e = this.entry();
    e.tabs.push(tab);
    e.activeIndex = e.tabs.length - 1;
    this.body.appendChild(tab.el);
    tab.start();
    this.renderAll();
    this.reportOpenChange();
    requestAnimationFrame(() => this.reflow());
  }

  closeTab(tab, alreadyExited = false) {
    const e = this.entry();
    if (!e) return;
    const idx = e.tabs.indexOf(tab);
    if (idx === -1) return;
    e.tabs.splice(idx, 1);
    tab.el.remove();
    if (!alreadyExited) tab.destroy();
    e.activeIndex = Math.min(e.activeIndex, e.tabs.length - 1);
    this.renderAll();
    this.reportOpenChange();
  }

  selectTab(index) {
    const e = this.entry();
    if (!e) return;
    e.activeIndex = index;
    this.renderAll();
  }

  reportOpenChange() {
    (this.cb.onOpenChange ?? (() => {}))(this.activeTabs().length > 0);
  }

  renderAll() {
    this.renderTabStrip();
    const tabs = this.activeTabs();
    const e = this.entry();
    for (let i = 0; i < tabs.length; i += 1) {
      tabs[i].el.hidden = !e || i !== e.activeIndex;
    }
    this.emptyEl.hidden = tabs.length > 0;
    const active = e && e.activeIndex >= 0 ? tabs[e.activeIndex] : null;
    this.titleEl.textContent = active ? `${active.shell} — ${projectTail(active.cwd)}` : "Terminal";
    if (active) requestAnimationFrame(() => this.reflow());
  }

  renderTabStrip() {
    this.tabStripEl.innerHTML = "";
    const tabs = this.activeTabs();
    const e = this.entry();
    tabs.forEach((tab, i) => {
      const el = document.createElement("div");
      el.className = "term-tab" + (e && i === e.activeIndex ? " active" : "");
      const label = document.createElement("span");
      label.className = "term-tab-label";
      label.textContent = tab.title || tab.shell;
      const close = smallIconButton("close", "Close terminal");
      close.classList.add("term-tab-close");
      close.addEventListener("click", (ev) => {
        ev.stopPropagation();
        this.closeTab(tab);
      });
      el.append(label, close);
      el.addEventListener("click", () => this.selectTab(i));
      this.tabStripEl.appendChild(el);
    });
    this.tabStripEl.hidden = tabs.length === 0;
  }

  reflow() {
    const active = this.activeTab();
    if (!active) return;
    const { cols, rows } = measureGrid(active.el);
    if (cols > 0 && rows > 0) {
      active.resize(cols, rows);
      api.terminalResize(active.id, cols, rows).catch(() => {});
    }
  }

  activeTab() {
    const e = this.entry();
    if (!e || e.activeIndex < 0) return null;
    return e.tabs[e.activeIndex] ?? null;
  }

  // Keyboard input for the active tab, wired once from app.js against the
  // panel's own root element (`el.addEventListener("keydown", ...)` at
  // construction would fire before the pane is even mounted under
  // `rightcol`'s panel list, so app.js calls this the same way it wires
  // every other cross-module callback).
  handleKeyDown(e) {
    const tab = this.activeTab();
    if (!tab) return false;
    const bytes = keyToBytes(e);
    if (bytes == null) return false;
    tab.sendKey(bytes);
    return true;
  }

  handlePaste(e) {
    const tab = this.activeTab();
    if (!tab) return false;
    const text = e.clipboardData?.getData("text/plain");
    if (!text) return false;
    tab.paste(text);
    return true;
  }
}

function projectTail(cwd) {
  if (!cwd) return "";
  const parts = cwd.replace(/[\\/]+$/, "").split(/[\\/]/);
  return parts[parts.length - 1] || cwd;
}

// `container` is the `.term-screen` itself (not its parent panel body):
// its own padding must come off the box before dividing by the cell size,
// or the computed column/row count overshoots what the row text can
// actually fit and every row reads as overflowing (`getBoundingClientRect`
// is the border box, padding included, but a monospace row's own text sits
// inside the padding, in the content box alone).
function measureGrid(container) {
  const probe = document.createElement("span");
  probe.className = "term-measure";
  probe.textContent = "MMMMMMMMMM";
  container.appendChild(probe);
  const rect = probe.getBoundingClientRect();
  container.removeChild(probe);
  const cellW = rect.width / 10 || 8;
  const cellH = rect.height || 16;
  container.style.setProperty("--term-cell-w", `${cellW}px`);
  container.style.setProperty("--term-cell-h", `${cellH}px`);
  const style = getComputedStyle(container);
  const padX = Number.parseFloat(style.paddingLeft) + Number.parseFloat(style.paddingRight);
  const padY = Number.parseFloat(style.paddingTop) + Number.parseFloat(style.paddingBottom);
  const box = container.getBoundingClientRect();
  const cols = Math.max(20, Math.floor((box.width - padX) / cellW));
  const rows = Math.max(6, Math.floor((box.height - padY) / cellH));
  return { cols, rows };
}

// --- Keyboard -> bytes ---

function keyToBytes(e) {
  const enc = (s) => new TextEncoder().encode(s);
  if (e.ctrlKey && !e.altKey && !e.metaKey && e.key.length === 1) {
    const c = e.key.toUpperCase().charCodeAt(0);
    if (c >= 65 && c <= 95) return new Uint8Array([c - 64]);
    return null;
  }
  switch (e.key) {
    case "Enter":
      return enc("\r");
    case "Backspace":
      return enc("\x7f");
    case "Tab":
      return enc("\t");
    case "Escape":
      return enc("\x1b");
    case "ArrowUp":
      return enc("\u001b[A");
    case "ArrowDown":
      return enc("\u001b[B");
    case "ArrowRight":
      return enc("\u001b[C");
    case "ArrowLeft":
      return enc("\u001b[D");
    case "Home":
      return enc("\u001b[H");
    case "End":
      return enc("\u001b[F");
    case "Delete":
      return enc("\u001b[3~");
    case "PageUp":
      return enc("\u001b[5~");
    case "PageDown":
      return enc("\u001b[6~");
    default:
      if (e.key.length === 1 && !e.metaKey && !e.altKey) return enc(e.key);
      return null;
  }
}

// --- A small icon button, the same shape rightcol.js's own `iconButton`
// takes, duplicated here rather than imported since rightcol.js's version
// is a module private helper, not exported. ---

const ICON_PATHS = {
  "plus-small": '<path d="M8 4v8M4 8h8"/>',
  close: '<path d="M4 4l8 8M12 4l-8 8"/>',
  expand: '<path d="M6 3H3v3M10 3h3v3M6 13H3v-3M10 13h3v-3"/>',
};

function smallIconButton(name, label) {
  const b = document.createElement("button");
  b.type = "button";
  b.className = "icon-button";
  b.setAttribute("aria-label", label);
  b.title = label;
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("width", "13");
  svg.setAttribute("height", "13");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.4");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  svg.innerHTML = ICON_PATHS[name] ?? "";
  b.appendChild(svg);
  return b;
}

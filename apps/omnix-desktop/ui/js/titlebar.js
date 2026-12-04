// The title bar (spec section 1, Codex): the rail mark in the left corner
// a sidebar toggle, back and forward
// through the sessions opened in this window (`history.js`), then the words
// File, Edit, View, Help, each a small HTML dropdown: File (New session,
// Open folder, Quit in the app), Edit (Copy, Paste, acting on whatever field
// has focus), View (Toggle sidebar, Toggle right column, Settings), Help
// (Documentation, the version, Check for updates in the app). A row with a
// key shows it at its end: New session Ctrl+N, Close session
// Ctrl+W, Close right column Ctrl+Shift+W, Settings Ctrl+, (Cmd on macOS). This bar is
// the only menu on Windows and Linux; macOS adds a native File > Quit in
// the system bar (`main.rs`), and both run one shutdown.

import * as api from "./api.js";
import { copyVersion } from "./popovers.js";
import { railMark } from "./marks.js";
import { ariaKeys, keyHint } from "./settings-model.js";

export class TitleBar {
  // `onToggleSidebar`, `onToggleRightCol`, `onCloseRightCol`,
  // `onOpenSettings(section?)`, `onNewSession`, `onCloseSession`,
  // `onOpenFolder`, `onBack`, `onForward`, `getVersion` are optional.
  constructor(el, callbacks = {}) {
    this.el = el;
    this.cb = callbacks;
    this.openMenu = null;
    this.onOutside = (e) => {
      if (this.openMenu && !this.openMenu.wrap.contains(e.target)) this.closeMenu();
    };
    // Escape is handled once, in app.js, which asks this bar first
    // (`closeIfOpen`); a second document listener here could not stop the
    // central one and closed two layers at once.
    this.onKeydown = null;
    this.render();
  }

  /// `true` when a menu was open and is now closed, so the central Escape
  /// handler stops at this layer.
  closeIfOpen() {
    if (!this.openMenu) return false;
    this.closeMenu();
    return true;
  }

  closeMenu() {
    if (!this.openMenu) return;
    this.openMenu.dropdown.remove();
    this.openMenu.button.setAttribute("aria-expanded", "false");
    this.openMenu = null;
    document.removeEventListener("mousedown", this.onOutside);
  }

  openMenuFor(word, button, items, wrapEl) {
    if (this.openMenu?.button === button) {
      this.closeMenu();
      return;
    }
    this.closeMenu();
    const dropdown = document.createElement("div");
    dropdown.className = "titlebar-dropdown";
    dropdown.setAttribute("role", "menu");
    dropdown.setAttribute("aria-label", word);
    for (const item of items) {
      const row = document.createElement("button");
      row.type = "button";
      row.className = "titlebar-dropdown-row";
      row.textContent = item.label;
      row.setAttribute("role", "menuitem");
      // The key that does the same, drawn at the row's end.
      if (item.keys) {
        row.setAttribute("aria-label", item.label);
        row.setAttribute("aria-keyshortcuts", ariaKeys(item.keys));
        const hint = document.createElement("span");
        hint.className = "menu-shortcut";
        hint.textContent = item.keys;
        row.appendChild(hint);
      }
      if (item.disabled) {
        row.disabled = true;
        row.title = item.title ?? "Not available yet";
      } else {
        row.addEventListener("click", (e) => {
          this.closeMenu();
          item.onClick(e);
        });
      }
      dropdown.appendChild(row);
    }
    wrapEl.appendChild(dropdown);
    button.setAttribute("aria-expanded", "true");
    this.openMenu = { wrap: this.el, button, dropdown };
    setTimeout(() => document.addEventListener("mousedown", this.onOutside), 0);
  }

  // Back and Forward answer only where the history has a step to take.
  setHistory(canBack, canForward) {
    this.backEl.disabled = !canBack;
    this.forwardEl.disabled = !canForward;
  }

  render() {
    this.el.innerHTML = "";
    // The window's own mark, named for the app, in both the dev page and
    // the Tauri window (one bar serves both).
    const mark = document.createElement("span");
    mark.className = "titlebar-mark";
    mark.appendChild(railMark(16, "Omnix"));

    const toggle = button("Toggle sidebar", icon("sidebar"));
    toggle.addEventListener("click", () => (this.cb.onToggleSidebar ?? (() => {}))());

    const back = button("Back", icon("chevron-left"));
    back.title = "Back (Alt+Left)";
    back.addEventListener("click", () => (this.cb.onBack ?? (() => {}))());
    const forward = button("Forward", icon("chevron-right"));
    forward.title = "Forward (Alt+Right)";
    forward.addEventListener("click", () => (this.cb.onForward ?? (() => {}))());
    this.backEl = back;
    this.forwardEl = forward;
    this.setHistory(false, false);

    const sep = document.createElement("span");
    sep.className = "titlebar-sep";

    const menu = document.createElement("div");
    menu.className = "titlebar-menu";
    const words = {
      File: () => [
        { label: "New session", keys: keyHint("N"), onClick: () => (this.cb.onNewSession ?? (() => {}))() },
        // A native folder picker (Tauri) or a
        // path prompt (dev), the chosen cwd creating and selecting a session
        // the same way the sidebar's own folder row does.
        { label: "Open folder", onClick: () => (this.cb.onOpenFolder ?? (() => {}))() },
        // Back to the empty state; the session stays.
        { label: "Close session", keys: keyHint("W"), onClick: () => (this.cb.onCloseSession ?? (() => {}))() },
        // The app's own shutdown; the dev harness has no app to quit.
        ...(api.isTauriApp ? [{ label: "Quit", onClick: (e) => api.quitApp(e) }] : []),
      ],
      Edit: () => [
        { label: "Copy", onClick: () => document.execCommand("copy") },
        { label: "Paste", onClick: () => document.execCommand("paste") },
      ],
      View: () => [
        { label: "Toggle sidebar", onClick: () => (this.cb.onToggleSidebar ?? (() => {}))() },
        { label: "Toggle right column", onClick: () => (this.cb.onToggleRightCol ?? (() => {}))() },
        {
          label: "Close right column",
          keys: keyHint("W", { shift: true }),
          onClick: () => (this.cb.onCloseRightCol ?? (() => {}))(),
        },
        { label: "Settings", keys: keyHint(","), onClick: () => (this.cb.onOpenSettings ?? (() => {}))() },
      ],
      Help: () => {
        const version = (this.cb.getVersion ?? (() => null))();
        return [
          { label: "Documentation", onClick: () => (this.cb.onOpenSettings ?? (() => {}))("About") },
          version
            ? { label: `Version ${version}`, onClick: () => copyVersion(version) }
            : { label: "Version", disabled: true, title: "The server has not answered GET /health yet" },
          // Settings > About holds the check and says what it found.
          ...(api.isTauriApp
            ? [
                { label: "Check for updates", onClick: () => (this.cb.onOpenSettings ?? (() => {}))("About") },
                // desktop.log and serve.log.
                { label: "Open logs folder", onClick: () => api.openLogs() },
              ]
            : []),
        ];
      },
    };
    for (const [word, buildItems] of Object.entries(words)) {
      // Each word gets its own positioned wrapper so the dropdown (a
      // sibling of the button, not a child of it, since a button cannot
      // contain other interactive elements) anchors under that word
      // instead of under the whole menu strip.
      const wrap = document.createElement("div");
      wrap.className = "titlebar-menu-item";
      const item = document.createElement("button");
      item.type = "button";
      item.textContent = word;
      item.setAttribute("aria-haspopup", "true");
      item.setAttribute("aria-expanded", "false");
      item.addEventListener("click", () => this.openMenuFor(word, item, buildItems(), wrap));
      wrap.appendChild(item);
      menu.appendChild(wrap);
    }

    this.el.append(mark, toggle, back, forward, sep, menu);
  }
}

function button(label, svg) {
  const b = document.createElement("button");
  b.type = "button";
  b.setAttribute("aria-label", label);
  b.appendChild(svg);
  return b;
}

function icon(name) {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("width", "16");
  svg.setAttribute("height", "16");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.5");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("aria-hidden", "true");
  const paths = {
    sidebar: '<rect x="2" y="3" width="12" height="10" rx="1.5"/><path d="M6.5 3v10"/>',
    "chevron-left": '<path d="M10 3.5 6 8l4 4.5"/>',
    "chevron-right": '<path d="M6 3.5 10 8l-4 4.5"/>',
  };
  svg.innerHTML = paths[name] ?? "";
  return svg;
}

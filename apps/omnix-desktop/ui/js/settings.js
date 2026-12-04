// Settings (Codex's page shape, spec section 7): opened from Customize, the
// account menu and Ctrl+,. "Back to app", a search field, section groups
// (Personal, Integrations, Coding). General names the active session and
// its mode; Appearance carries the theme and animation controls; Routes
// reads GET /routes; Mascot reads pet_skin; Plugins is the plugin host's.
// The rest is in `settings-panes.js`: the
// notification toggles and the push to talk key in the desktop's own
// settings file, Voice and Providers from GET /doctor, Permissions and
// Hooks from GET /settings and the trust store, Usage per session, and
// About with the version and the docs. Every value is read, never made up.

import { routes as fetchRoutes, petSkin, settingsLevels, isTauriApp, isPhone } from "./api.js";
import { MODES } from "./composer.js";
import { markElement } from "./marks.js";
import { setStartUsageOn, startUsageOn } from "./start-usage.js";
import { renderPluginsSettings } from "./plugins.js";
import { dismissFlash } from "./notice.js";
import {
  controlRow,
  displayRow,
  renderAbout,
  renderAppLife,
  renderHooks,
  renderMcp,
  renderMods,
  renderNotifications,
  renderPermissions,
  renderProviders,
  renderRemote,
  renderShortcuts,
  renderUsage,
  renderVoice,
  segmented,
} from "./settings-panes.js";

const SECTIONS = {
  Personal: ["General", "Appearance", "Notifications", "Voice", "Mascot", "Keyboard shortcuts", "Usage", "About"],
  // Remote is the desktop's: its routes answer a phone 403.
  Integrations: ["Providers", "Routes", "MCP servers", "Plugins", ...(isPhone ? [] : ["Mods", "Remote"])],
  Coding: ["Permissions", "Hooks"],
};

export class Settings {
  // `onClose()`, `onThemeChange(theme)`, `onAnimationsChange(mode)` are
  // optional; `getState()` returns `{sessionRow, sessions}` fresh each time
  // a section needs live data, so Settings never goes stale on its own.
  constructor(el, callbacks = {}) {
    this.el = el;
    this.cb = callbacks;
    this.active = "General";
    this.theme = document.documentElement.getAttribute("data-theme") || "system";
    this.animations = readStoredMotion();
    applyMotion(this.animations);
    this.build();
  }

  build() {
    this.el.innerHTML = "";
    this.el.className = "settings-page";
    const left = document.createElement("div");
    left.className = "settings-left";
    const back = document.createElement("button");
    back.type = "button";
    back.className = "back-to-app";
    back.textContent = "← Back to app";
    back.addEventListener("click", () => this.close());
    const search = document.createElement("input");
    search.type = "search";
    search.placeholder = "Search";
    search.className = "settings-search";
    // Search was an enabled field that
    // filtered nothing. It filters the nav rows below by label, hiding a
    // group's own heading when every row under it is hidden.
    search.addEventListener("input", () => this.filterNav(search.value));
    left.append(back, search);

    this.navGroups = [];
    for (const [group, items] of Object.entries(SECTIONS)) {
      const groupLabel = document.createElement("div");
      groupLabel.className = "settings-group-label";
      groupLabel.textContent = group;
      left.appendChild(groupLabel);
      const ul = document.createElement("ul");
      const rows = [];
      for (const item of items) {
        const li = document.createElement("li");
        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = "settings-nav-row";
        btn.textContent = item;
        btn.setAttribute("aria-current", String(item === this.active));
        btn.addEventListener("click", () => {
          this.active = item;
          this.render();
        });
        li.appendChild(btn);
        ul.appendChild(li);
        rows.push({ label: item, li });
      }
      left.appendChild(ul);
      this.navGroups.push({ groupLabel, rows });
    }

    this.contentEl = document.createElement("div");
    this.contentEl.className = "settings-content";

    this.el.append(left, this.contentEl);
    this.renderContent();
  }

  render() {
    for (const btn of this.el.querySelectorAll(".settings-nav-row")) {
      btn.setAttribute("aria-current", String(btn.textContent === this.active));
    }
    this.renderContent();
  }

  filterNav(query) {
    const q = query.trim().toLowerCase();
    for (const { groupLabel, rows } of this.navGroups) {
      let anyVisible = false;
      for (const { label, li } of rows) {
        const visible = q === "" || label.toLowerCase().includes(q);
        li.hidden = !visible;
        if (visible) anyVisible = true;
      }
      groupLabel.hidden = !anyVisible;
    }
  }

  // Opens `section` (Get help opens About, the usage popover's breakdown
  // Usage).
  go(section) {
    this.active = section;
    this.render();
  }

  async renderContent() {
    this.contentEl.innerHTML = "";
    const title = document.createElement("h2");
    title.textContent = this.active;
    this.contentEl.appendChild(title);
    const state = (this.cb.getState ?? (() => ({ sessionRow: null, sessions: [], health: null })))();
    // A pane that answers after the person moved on draws into this
    // element, which is no longer on the page.
    const pane = document.createElement("div");
    pane.className = "settings-pane";
    this.contentEl.appendChild(pane);
    const ctx = { ...state, go: (section) => this.go(section) };
    switch (this.active) {
      case "General":
        await this.renderGeneral(pane, state.sessionRow);
        break;
      case "Appearance":
        this.renderAppearance(pane);
        break;
      case "Notifications":
        await renderNotifications(pane);
        break;
      case "Voice":
        await renderVoice(pane, ctx);
        break;
      case "Keyboard shortcuts":
        await renderShortcuts(pane);
        break;
      case "Providers":
        await renderProviders(pane);
        break;
      case "Routes":
        await this.renderRoutes(pane);
        break;
      case "Mascot":
        await this.renderMascot(pane);
        break;
      case "Usage":
        renderUsage(pane, ctx);
        break;
      case "About":
        await renderAbout(pane, ctx);
        break;
      case "Plugins":
        await renderPluginsSettings(pane);
        break;
      case "Remote":
        await renderRemote(pane);
      case "MCP servers":
        await renderMcp(pane, ctx);
        break;
      case "Mods":
        await renderMods(pane);
        break;
      case "Permissions":
        await renderPermissions(pane, ctx);
        break;
      case "Hooks":
        await renderHooks(pane, ctx);
        break;
    }
  }

  // The active session and the mode its turns start in, which its
  // folder's settings set (Permissions shows them file by file) and the
  // composer's permission chip overrides for one turn. The modes are the
  // chip's own five in its words; nothing here
  // writes `permissions.defaultMode`, since no route writes a settings
  // file.
  async renderGeneral(el, sessionRow) {
    el.appendChild(
      displayRow("Active session", sessionRow ? (sessionRow.title || sessionRow.id || "") : "No session selected"),
    );
    // The app's own switches, with or without a
    // session; the dev harness has no app.
    if (isTauriApp) renderAppLife(el);
    if (!sessionRow) return;
    el.appendChild(displayRow("Session id", sessionRow.id ?? ""));
    if (sessionRow.cwd) el.appendChild(displayRow("Folder", sessionRow.cwd));
    let settings = null;
    if (sessionRow.cwd) {
      try {
        settings = await settingsLevels(sessionRow.cwd);
      } catch {
        settings = null;
      }
    }
    const view = defaultModeView(sessionRow.mode, settings);
    const head = document.createElement("h3");
    head.className = "settings-subhead";
    head.textContent = "Default mode";
    const list = document.createElement("ul");
    list.className = "settings-modes";
    for (const row of view.rows) {
      const li = document.createElement("li");
      li.className = row.current ? "settings-mode is-current" : "settings-mode";
      if (row.current) li.setAttribute("aria-current", "true");
      li.title = row.desc;
      const label = document.createElement("span");
      label.className = "settings-mode-label";
      label.textContent = row.label;
      const desc = document.createElement("span");
      desc.className = "settings-mode-desc";
      desc.textContent = row.desc;
      li.append(label, desc);
      list.appendChild(li);
    }
    el.append(head, list);
    for (const line of [...view.lines, view.warn].filter(Boolean)) {
      const p = document.createElement("p");
      p.className = line === view.warn ? "settings-note is-error" : "settings-note";
      p.textContent = line;
      el.appendChild(p);
    }
  }

  renderAppearance(el) {
    const wrap = document.createElement("div");
    wrap.className = "appearance-section";
    const themeRow = controlRow("Theme");
    themeRow.appendChild(
      themeButtons(this.theme, (value) => {
        this.theme = value;
        document.documentElement.setAttribute("data-theme", value === "system" ? "" : value);
        (this.cb.onThemeChange ?? (() => {}))(value);
      }),
    );
    wrap.appendChild(themeRow);

    // No font control: the bundle ships one conversation face, IBM Plex
    // Sans (ui/fonts), so a select would offer nothing to pick.

    const animRow = controlRow("Animations");
    const animSeg = segmented(
      [
        { value: "system", label: "System" },
        { value: "reduced", label: "Reduced" },
      ],
      this.animations,
      (value) => {
        this.animations = value;
        applyMotion(value);
        (this.cb.onAnimationsChange ?? (() => {}))(value);
      },
    );
    animRow.appendChild(animSeg);
    wrap.appendChild(animRow);

    // The start usage setting: this browser's storage, so it is
    // reachable in the browser and phone clients as Motion is.
    const usageRow = controlRow("Usage on the start screen");
    usageRow.title = "Each provider's limits, the history over 7 days, 30 days or all time with a per-model view, and the last session, while no session has begun.";
    const usageSwitch = document.createElement("input");
    usageSwitch.type = "checkbox";
    usageSwitch.className = "settings-switch";
    usageSwitch.checked = startUsageOn();
    usageSwitch.setAttribute("aria-label", "Usage on the start screen");
    usageSwitch.addEventListener("change", () => {
      setStartUsageOn(usageSwitch.checked);
      document.dispatchEvent(new CustomEvent("omnix:start-usage"));
    });
    usageRow.appendChild(usageSwitch);
    wrap.appendChild(usageRow);

    el.appendChild(wrap);
  }

  async renderRoutes(el) {
    try {
      const table = await fetchRoutes();
      const list = document.createElement("div");
      list.className = "routes-list";
      for (const entry of table ?? []) {
        const first = (entry.candidates ?? [])[0];
        list.appendChild(
          providerRow(
            first?.provider,
            first?.model,
            entry.capability ?? "?",
            `floor ${entry.floor ?? "?"}, ${(entry.candidates ?? []).length} candidate(s)`,
          ),
        );
      }
      if (!table || table.length === 0) {
        list.appendChild(displayRow("Routes", "No routes yet"));
      }
      el.appendChild(list);
    } catch (err) {
      el.appendChild(displayRow("Routes", "Not available: no connection"));
    }
  }

  async renderMascot(el) {
    const skin = await petSkin();
    el.appendChild(displayRow("Palette", skin?.palette ?? "Not readable in dev mode"));
    el.appendChild(displayRow("Accessory", skin?.accessory ?? "None"));
  }

  get isOpen() {
    return !this.el.hidden;
  }

  open(section = null) {
    this.el.hidden = false;
    if (section) this.active = section;
    // A plugin's load failure flashed over the main window reads twice
    // beside its card here.
    dismissFlash();
    this.render();
  }

  close() {
    this.el.hidden = true;
    (this.cb.onClose ?? (() => {}))();
  }
}

// A provider row, its mark at 16 px: the row label carries
// the capability, the mark and model sit before it, from the route's first
// candidate.
function providerRow(provider, model, label, value) {
  const row = displayRow(label, value);
  const mark = markElement(provider, model, 16);
  if (mark) {
    const l = row.querySelector(".row-label");
    l.textContent = "";
    l.appendChild(mark);
    l.appendChild(document.createTextNode(` ${label}`));
  }
  return row;
}

// Animations' "reduced" segment: persisted per
// viewer, not per session, in `localStorage`, wrapped in `try` since a
// private window or blocked site data can throw or come back empty on
// either call.
const MOTION_KEY = "omnix-desktop.motion";

function readStoredMotion() {
  try {
    return localStorage.getItem(MOTION_KEY) === "reduced" ? "reduced" : "system";
  } catch {
    return "system";
  }
}

function applyMotion(mode) {
  document.documentElement.setAttribute("data-motion", mode === "reduced" ? "reduced" : "");
  try {
    localStorage.setItem(MOTION_KEY, mode);
  } catch {
    // Per-viewer convenience only; a page that cannot store it still works.
  }
}

// The theme control: three icon buttons (system, light, dark) rather than
// a text segmented control.
function themeButtons(active, onChange) {
  const wrap = document.createElement("div");
  wrap.className = "theme-buttons";
  const options = [
    { value: "system", label: "Match system", icon: "monitor" },
    { value: "light", label: "Light", icon: "sun" },
    { value: "dark", label: "Dark", icon: "moon" },
  ];
  for (const opt of options) {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "theme-button";
    btn.setAttribute("aria-label", opt.label);
    btn.setAttribute("aria-pressed", String(opt.value === active));
    btn.title = opt.label;
    btn.appendChild(themeIcon(opt.icon));
    btn.addEventListener("click", () => {
      onChange(opt.value);
      for (const sib of wrap.children) {
        sib.setAttribute("aria-pressed", String(sib === btn));
      }
    });
    wrap.appendChild(btn);
  }
  return wrap;
}

function themeIcon(name) {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("width", "16");
  svg.setAttribute("height", "16");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.5");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  const paths = {
    monitor:
      '<rect x="1.5" y="2.5" width="13" height="8.5" rx="1"/><path d="M5.5 14.5h5M8 11v3.5"/>',
    sun: '<circle cx="8" cy="8" r="3"/><path d="M8 1.5v1.5M8 13v1.5M2.5 8H1M15 8h-1.5M3.5 3.5l1 1M11.5 11.5l1 1M3.5 12.5l1-1M11.5 4.5l1-1"/>',
    moon: '<path d="M13.5 9.3A6 6 0 1 1 6.7 2.5a4.7 4.7 0 0 0 6.8 6.8Z"/>',
  };
  svg.innerHTML = paths[name] ?? "";
  return svg;
}

// Settings > General's default mode: the picker's
// five rows with the session's own marked, the lines that explain it, and
// `warn` when `GET /settings` names a refused file, since a refused file
// runs every mode as `default` (`permissions.rs`'s `cap`) on the own loop
// and as `dontAsk` on the `claude_code` route (`configure_claude_code`).
export function defaultModeView(mode, settings) {
  const current = mode ?? "default";
  const rows = MODES.map((m) => ({ value: m.value, label: m.label, desc: m.desc, current: m.value === current }));
  const lines = [];
  if (current === "dontAsk") {
    lines.push("This session runs Don't ask, which a settings file set: nothing asks, anything not allowed is refused.");
  }
  lines.push(
    "Set by permissions.defaultMode in this folder's settings files, each shown under Permissions; the composer's chip picks another for one turn.",
  );
  lines.push(
    "A refused settings file runs every mode as Ask on Omnix's own loop and as Don't ask on the claude_code route, Auto included; disableAutoMode runs Auto as Ask.",
  );
  lines.push("disableBypassPermissionsMode in any settings file runs Bypass permissions as Ask.");
  const errors = settings?.errors ?? [];
  const warn = errors.length
    ? `A settings file is refused, so every mode here runs as Ask (Don't ask on the claude_code route), Auto included: ${errors.join("; ")}`
    : null;
  return { rows, lines, warn };
}

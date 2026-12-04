// Popovers (spec section 8): the account menu (from the sidebar footer) and
// the usage popover (from the composer's usage chip). Both anchor under the
// element that opened them and close on an outside click; Escape is handled
// by app.js's single, ordered handler.

import * as api from "./api.js";
import { flash } from "./notice.js";

export class Popovers {
  // `onOpenSettings(section?)`, `getActiveSessionId()` and `getVersion()`
  // are optional.
  constructor(el, callbacks = {}) {
    this.el = el;
    this.cb = callbacks;
    this.current = null;
    this.onOutside = (e) => {
      if (this.current && !this.el.contains(e.target) && e.target !== this.current.anchor) this.close();
    };
  }

  get isOpen() {
    return this.current !== null;
  }

  close() {
    this.el.innerHTML = "";
    this.el.hidden = true;
    this.current = null;
    document.removeEventListener("mousedown", this.onOutside);
  }

  openAccountMenu(anchor) {
    this.openWith(anchor, this.buildAccountMenu(), 412);
  }

  // The usage popover reads "last input
  // tokens / context window" off the session's own log, not a value the
  // caller has already computed, since the two numbers live on different
  // item kinds (`usage`'s `input`, `route`'s `context_window`,
  // docs/omnix.md 4.10) that no other module merges. `sessionId` is the session
  // to read; `budget` is the session's `max_budget_usd` when its header
  // carries one, else null (no session header carries one, so this shows
  // "no run budget", named rather than silently worked around).
  openUsagePopover(anchor, sessionId, budget) {
    this.openWith(anchor, this.buildUsagePopover(null, budget), 500);
    if (!sessionId) return;
    api
      .session(sessionId)
      .then((items) => {
        // The popover may have closed, or reopened for a different anchor,
        // while this fetch was in flight; a stale response redrawing it
        // over whatever is showing now would be a bug, not a feature.
        if (this.current?.anchor !== anchor) return;
        const rect = this.current.rect;
        let usage = null;
        let contextWindow = null;
        for (const item of items) {
          if (item.item === "usage") usage = item.data;
          if (item.item === "route" && typeof item.data?.context_window === "number") {
            contextWindow = item.data.context_window;
          }
        }
        this.el.innerHTML = "";
        const refreshed = this.buildUsagePopover(
          usage ? { ...usage, contextWindow } : null,
          budget,
        );
        this.el.appendChild(refreshed);
        positionNear(refreshed, rect, 500);
      })
      .catch((err) => console.error("failed to load session usage", err));
  }

  // `#popovers` (`popovers.css`) is `position:
  // fixed; inset: 0`, so setting `top`/`bottom`/`left` on it does nothing:
  // `right: 0` and `top: 0` from `inset` always win, and every popover
  // rendered as a full width strip pinned to the window top. The popover
  // panel itself (`contentEl`, a direct child) is the element that needs
  // positioning; `width` is the panel's own width (the account menu about
  // 412px, the usage popover about 500px), not the CSS `min-width` alone.
  openWith(anchor, contentEl, width) {
    // Measured before the popover being replaced goes: an anchor inside it (the
    // account menu's Usage row) leaves the page with it.
    const rect = anchor.getBoundingClientRect();
    this.el.innerHTML = "";
    this.el.hidden = false;
    this.el.appendChild(contentEl);
    positionNear(contentEl, rect, width);
    this.current = { anchor, rect };
    // Deferred so the same click that opened the popover does not also
    // close it as an "outside" click.
    setTimeout(() => document.addEventListener("mousedown", this.onOutside), 0);
  }

  buildAccountMenu() {
    const wrap = document.createElement("div");
    wrap.className = "popover account-menu";
    const header = document.createElement("div");
    header.className = "popover-header";
    header.textContent = "Omnix";
    wrap.appendChild(header);
    wrap.appendChild(
      menuRow("settings", "Settings", "Ctrl+,", () => (this.cb.onOpenSettings ?? (() => {}))()),
    );
    // "Usage" reopens the usage popover anchored under the account menu;
    // "Get help" opens Settings > About, the version and the desktop's own
    // doc as `GET /docs` serves it.
    wrap.appendChild(
      menuRow("usage", "Usage", null, (e) => {
        const sessionId = (this.cb.getActiveSessionId ?? (() => null))();
        this.openUsagePopover(e.currentTarget, sessionId, null);
      }),
    );
    wrap.appendChild(menuRow("help", "Get help", null, () => this.openSettings("About")));
    wrap.appendChild(hairline());
    // The version and commit `GET /health` answered; a click copies them.
    const version = (this.cb.getVersion ?? (() => null))();
    const versionRow = menuRow(
      "version",
      version ? `Version ${version}` : "Version",
      null,
      () => {
        this.close();
        copyVersion(version);
      },
      !version,
      version ? "Copy the version" : "The server has not answered GET /health yet",
    );
    wrap.appendChild(versionRow);
    // Quit runs the app's own shutdown; the dev harness has no app to quit.
    if (api.isTauriApp) {
      wrap.appendChild(menuRow("quit", "Quit", null, (e) => api.quitApp(e)));
    }
    return wrap;
  }

  openSettings(section) {
    this.close();
    (this.cb.onOpenSettings ?? (() => {}))(section);
  }

  buildUsagePopover(usage, budget) {
    const wrap = document.createElement("div");
    wrap.className = "popover usage-popover";

    const known =
      usage && typeof usage.input === "number" && typeof usage.contextWindow === "number";
    const pct = known ? Math.min(100, Math.round((usage.input / usage.contextWindow) * 100)) : 0;

    const row = document.createElement("div");
    row.className = "usage-row";
    const label = document.createElement("span");
    label.textContent = "Context window";
    const value = document.createElement("span");
    value.textContent = known ? `${usage.input} / ${usage.contextWindow} (${pct}%)` : "unknown";
    row.append(label, value);
    wrap.appendChild(row);
    wrap.appendChild(usageBar(pct));

    const planSection = document.createElement("div");
    planSection.className = "usage-plan-section";
    if (budget) {
      planSection.appendChild(planLimitRow("Run budget", budget, null));
    } else {
      const none = document.createElement("p");
      none.className = "usage-empty";
      none.textContent = "No run budget set for this session.";
      planSection.appendChild(none);
    }
    wrap.appendChild(planSection);

    // Settings > Usage: every session's tokens and cost in one table.
    const breakdown = document.createElement("button");
    breakdown.type = "button";
    breakdown.className = "usage-breakdown-link";
    breakdown.textContent = "See detailed breakdown";
    breakdown.addEventListener("click", () => this.openSettings("Usage"));
    wrap.appendChild(breakdown);

    return wrap;
  }
}

// `menuRow` took an icon name and dropped it.
// Icons match the composer's own inline-SVG style (`composer.js`'s
// `svgIcon`), duplicated here rather than shared, the same way `sidebar.js`
// keeps its own copy: no module in this codebase exports one.
function menuRow(icon, label, shortcut, onClick, disabled = false, title = null) {
  const row = document.createElement("button");
  row.type = "button";
  row.className = "menu-row";
  row.disabled = disabled;
  if (title) row.title = title;
  row.appendChild(svgIcon(icon));
  const l = document.createElement("span");
  l.textContent = label;
  row.appendChild(l);
  if (shortcut) {
    const s = document.createElement("span");
    s.className = "menu-shortcut";
    s.textContent = shortcut;
    row.appendChild(s);
  }
  if (onClick) row.addEventListener("click", onClick);
  return row;
}

// The version line on the clipboard, said with a flash either way.
export function copyVersion(version) {
  if (!version) return;
  const text = `Omnix ${version}`;
  const done = navigator.clipboard?.writeText(text) ?? Promise.reject(new Error("no clipboard"));
  done.then(
    () => flash(`Copied ${text}`),
    () => flash("Could not copy the version", { error: true }),
  );
}

function usageBar(pct) {
  const bar = document.createElement("div");
  bar.className = "usage-bar";
  const fill = document.createElement("div");
  fill.className = "usage-bar-fill";
  fill.style.width = `${pct}%`;
  bar.appendChild(fill);
  return bar;
}

function planLimitRow(label, value) {
  const row = document.createElement("div");
  row.className = "plan-limit-row";
  const l = document.createElement("span");
  l.textContent = label;
  const v = document.createElement("span");
  v.textContent = value;
  row.append(l, v);
  return row;
}

function hairline() {
  const hr = document.createElement("div");
  hr.className = "popover-hairline";
  return hr;
}

function svgIcon(name) {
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
  svg.classList.add("menu-row-icon");
  const paths = {
    settings:
      '<circle cx="8" cy="8" r="2"/><path d="M8 1.5v1.5M8 13v1.5M14.5 8h-1.5M3 8H1.5M12.5 3.5l-1 1M4.5 11.5l-1 1M12.5 12.5l-1-1M4.5 4.5l-1-1"/>',
    usage: '<path d="M2.5 12.5a5.5 5.5 0 0 1 11 0"/><path d="M8 12.5 10.5 7"/>',
    help: '<circle cx="8" cy="8" r="6"/><path d="M6.2 6.3a1.8 1.8 0 1 1 2.6 1.6c-.6.3-.8.6-.8 1.3v.3"/><path d="M8 11.6h.01"/>',
    version: '<circle cx="8" cy="8" r="6"/><path d="M8 5v3.5l2 1.2"/>',
    quit: '<path d="M6.5 2.5H4a1.5 1.5 0 0 0-1.5 1.5v8A1.5 1.5 0 0 0 4 13.5h2.5M11 11l3-3-3-3M14 8H6"/>',
  };
  svg.innerHTML = paths[name] ?? "";
  return svg;
}

function positionNear(popoverEl, rect, width) {
  popoverEl.style.position = "fixed";
  popoverEl.style.width = `${width}px`;
  popoverEl.style.bottom = `${Math.max(8, window.innerHeight - rect.top + 6)}px`;
  const left = Math.min(Math.max(8, rect.left), window.innerWidth - width - 8);
  popoverEl.style.left = `${left}px`;
}

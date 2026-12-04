// Right column (Claude, spec section 6; docs/omnix.md 4.16): stacked
// floating panels, in the Claude desktop app's own order, "Background tasks" (one card per
// child agent, long command, or running top level session, an in progress
// group and a "Done N" row for finished ones with a clear icon), "Browser" (a
// real browser pane: a tab strip, a toolbar, and a viewport, with the
// launch.json Servers list folded into its own collapsed-by-default section
// so the viewport gets the height), the Terminal pane and the diff pane. Each
// panel carries its own title bar with an expand and a close control. The
// header's icons toggle the whole column open on a given pane; under 800 px
// the sidebar collapses and the column still pushes (base.css), nothing
// overlays; under 560px of #main's own width the column collapses outright
// (app.js's ResizeObserver).

import { launchConfig } from "./api.js";
import * as api from "./api.js";
import { markElement } from "./marks.js";
import { DiffPane } from "./diff-pane.js";
import { TerminalPanel } from "./terminal.js";
import { toolDisplayName } from "./exec.js";
import { mountPluginSlot } from "./plugins.js";
import { childCardExtras, childSignature } from "./agents.js";
import { flash } from "./notice.js";

export class RightColumn {
  // `onSelectSession(id)`, `onOpenSession` etc are optional; `shellEl` is
  // toggled with `rightcol-open` whenever this column, or the diff pane
  // inside it, opens or closes.
  constructor(el, shellEl, callbacks = {}) {
    this.el = el;
    this.shellEl = shellEl;
    this.cb = callbacks;
    this.isOpen = false;
    this.doneCount = 0;
    this.rows = [];
    this.inProgressRows = [];
    this.doneRows = [];
    this.doneVisible = false;
    this.clearedIds = new Set();
    // Drawn cards by row id (`{sig, card, tick}`)
    // and the one interval that ticks the running ones.
    this.cards = new Map();
    this.ticker = null;
    // Cards whose Stop was pressed and has not failed.
    this.aborting = new Set();
    // The browser pane's own tabs: `{id, url,
    // title}`, mirroring the Tauri side's `TabInfo` in dev mode too, where
    // an id is invented locally since there is no Rust side to hand one
    // back.
    this.tabs = [];
    this.activeTabId = null;
    this.tabCounter = 0;
    this.currentCwd = null;
    this.serverStatus = new Map(); // name -> "idle" | "starting" | "running" | "error"
    // name -> the log file `launch_start` named for its command's output.
    this.serverLogs = new Map();
    // name -> why its last start failed, shown in its row.
    this.serverErrors = new Map();
    this.activeSessionId = null;
    // A delegated `Agent` tool call's own
    // group in `transcript.js`, mirrored here as a card (kind Agent) even
    // though it names no server-side session row of its own. Kept apart
    // from `this.rows` and merged into the same candidate set on every
    // recompute, so a group and a real background session are indistinguishable
    // once drawn.
    this.transcriptGroups = [];
    this.build();
    // Escape is handled by app.js's single, ordered handler; the column
    // does not close on Escape itself, or one press would collapse it along with
    // whatever else was open.
  }

  build() {
    this.el.innerHTML = "";

    // Terminal pane (header.js's terminal icon): a real
    // pty per tab, one tab set per session (`TerminalPanel.setSession`).
    this.terminalPanelEl = document.createElement("div");
    this.terminalPanel = new TerminalPanel(this.terminalPanelEl, {
      onOpenChange: (active) => (this.cb.onTerminalOpenChange ?? (() => {}))(active),
      onClose: () => this.close(),
    });

    // Background tasks panel (first in the stack)
    this.bgPanel = panel("Background tasks", { onExpand: () => {}, onClose: () => this.close() });
    this.bgPanel.el.classList.add("bg-panel");
    this.bgListEl = document.createElement("div");
    this.bgListEl.className = "bg-list";
    this.bgDoneListEl = document.createElement("div");
    this.bgDoneListEl.className = "bg-list bg-done-list";
    this.bgDoneListEl.hidden = true;
    this.bgDoneEl = document.createElement("button");
    this.bgDoneEl.type = "button";
    this.bgDoneEl.className = "bg-done-row";
    this.bgDoneEl.addEventListener("click", () => {
      this.doneVisible = !this.doneVisible;
      this.renderCards();
    });
    this.bgClearEl = iconButton("trash", "Clear finished tasks");
    this.bgClearEl.addEventListener("click", () => {
      for (const row of this.doneRows) this.clearedIds.add(row.id);
      this.setSessions(this.rows);
    });
    this.bgPanel.body.append(this.bgListEl);
    const doneRow = document.createElement("div");
    doneRow.className = "bg-done-wrap";
    doneRow.append(this.bgDoneEl, this.bgClearEl);
    this.bgPanel.body.append(doneRow, this.bgDoneListEl);

    // Browser panel (a Tauri child webview with tabs, a toolbar and
    // a viewport). The launch.json rows would squeeze the viewport down to
    // 327x304 sharing this panel, so they
    // live in their own collapsed-by-default section below the viewport
    // (`buildServersSection`) and the viewport gets the height.
    this.serversPanel = panel("Browser", { onExpand: () => {}, onClose: () => this.close() });
    // This panel fills the column's remaining height so its browser
    // viewport can grow with it (rightcol.css's `.panel-fill`).
    this.serversPanel.el.classList.add("panel-fill", "browser-panel");
    this.tabStripEl = document.createElement("div");
    this.tabStripEl.className = "tab-strip";
    this.toolbarEl = document.createElement("div");
    this.toolbarEl.className = "server-toolbar";
    this.backBtn = iconButton("chevron-left", "Back");
    this.backBtn.addEventListener("click", () => this.goBack());
    this.forwardBtn = iconButton("chevron-right", "Forward");
    this.forwardBtn.addEventListener("click", () => this.goForward());
    this.reloadBtn = iconButton("reload", "Reload");
    this.reloadBtn.addEventListener("click", () => this.reloadActive());
    this.urlInput = document.createElement("input");
    this.urlInput.type = "text";
    this.urlInput.className = "server-url-field";
    this.urlInput.setAttribute("aria-label", "Browser pane address");
    this.urlInput.placeholder = "http://localhost:port";
    this.urlInput.addEventListener("keydown", (e) => {
      if (e.key === "Enter") {
        e.preventDefault();
        this.navigateActive(this.urlInput.value.trim());
      }
    });
    this.toolbarEl.append(this.backBtn, this.forwardBtn, this.reloadBtn, this.urlInput);

    // The pane itself: an iframe stand-in in dev mode (no Tauri window to
    // embed a child webview inside), left empty in the app, where the real
    // child webview is layered on top of it natively (`browser_layout`
    // reads this element's own rectangle on resize).
    this.browserViewportEl = document.createElement("div");
    this.browserViewportEl.className = "browser-viewport";
    if (!api.isTauriApp) {
      this.browserViewportEl.title = "dev mode: an iframe stands in for the Tauri child webview";
    }

    // A collapsible section, closed by default, so the list takes no
    // height from the viewport above. `.claude/launch.json`
    // is edited outside this client, so this is read only, not a tab of its
    // own; it opens the same way any disclosure section does, by its own row.
    this.serversToggleEl = document.createElement("button");
    this.serversToggleEl.type = "button";
    this.serversToggleEl.className = "servers-toggle";
    this.serversSectionOpen = false;
    const serversLabel = document.createElement("span");
    serversLabel.textContent = "Servers";
    this.serversToggleEl.append(serversLabel, chevronRight());
    this.serversToggleEl.setAttribute("aria-label", "Toggle the servers list");
    this.serversToggleEl.addEventListener("click", () => {
      this.serversSectionOpen = !this.serversSectionOpen;
      this.serversSectionEl.hidden = !this.serversSectionOpen;
      this.serversToggleEl.classList.toggle("open", this.serversSectionOpen);
    });
    this.serversSectionEl = document.createElement("div");
    this.serversSectionEl.className = "servers-section";
    this.serversSectionEl.hidden = true;
    this.serverRowsEl = document.createElement("div");
    this.serverRowsEl.className = "server-rows";
    this.serverEmptyEl = document.createElement("p");
    this.serverEmptyEl.className = "server-empty";
    this.serverEmptyEl.textContent =
      "Run a server to preview your app, or enter a URL. Edit this list in .claude/launch.json.";
    this.serversSectionEl.append(this.serverRowsEl, this.serverEmptyEl);
    this.serversPanel.body.append(
      this.tabStripEl,
      this.toolbarEl,
      this.browserViewportEl,
      this.serversToggleEl,
      this.serversSectionEl,
    );

    this.browserResizeObserver = new ResizeObserver(() => this.reportBrowserLayout());
    this.browserResizeObserver.observe(this.browserViewportEl);

    // Diff review panel, opened in this same column as a fourth panel;
    // markup matches the class names diff-pane.js
    // already reads (.pane-header, .pane-close, .pane-file-list, .pane-diff).
    // `.rightcol-panel` makes it read as the same bordered floating card
    // every other panel is, and its own header gets an expand control too.
    this.diffPanelEl = document.createElement("div");
    this.diffPanelEl.id = "diff-pane";
    this.diffPanelEl.className = "rightcol-panel";
    this.diffPanelEl.hidden = true;
    this.diffPanelEl.setAttribute("aria-label", "Codex review pane");
    this.diffPanelEl.innerHTML = `
      <div class="pane-header panel-header">
        <span class="pane-title panel-title">Review</span>
        <span class="panel-header-actions">
          <button class="icon-button pane-expand" type="button" aria-label="Expand the review pane" title="Expand the review pane"><svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M6 3H3v3M10 3h3v3M6 13H3v-3M10 13h3v-3"/></svg></button>
          <button class="pane-close panel-close" type="button" aria-label="Close the diff review pane">×</button>
        </span>
      </div>
      <ul class="pane-file-list" aria-label="Changed files"></ul>
      <div class="pane-diff" aria-label="Selected file's diff"></div>`;
    this.diffPanelEl.querySelector(".pane-expand").addEventListener("click", (e) => {
      const expanded = this.diffPanelEl.classList.toggle("panel-expanded");
      const label = expanded ? "Restore the review pane" : "Expand the review pane";
      e.currentTarget.title = label;
      e.currentTarget.setAttribute("aria-label", label);
    });
    this.diffPane = new DiffPane(this.diffPanelEl, (open) => {
      if (open) this.open();
      (this.cb.onDiffOpenChange ?? (() => {}))(open);
    });

    // Stacking order matches the Claude desktop app: Background tasks, Browser,
    // Terminal, Diff; plugin panes come under them, and their
    // close closes the column as every core panel's does.
    const pluginPanes = mountPluginSlot("pane", document.createElement("div"), (title, o) =>
      panel(title, { ...o, onClose: () => this.close() }),
    );
    this.el.append(this.bgPanel.el, this.serversPanel.el, this.terminalPanelEl, this.diffPanelEl, pluginPanes);
    this.renderBrowser();

    // `transcript.js`'s own bus: a fresh group list on every open,
    // update and close of an in-transcript Agent group.
    document.addEventListener("omnix:agent-groups", (e) => {
      this.transcriptGroups = e.detail?.groups ?? [];
      this.recompute();
    });
  }

  open() {
    if (this.isOpen) return;
    this.isOpen = true;
    this.shellEl.classList.add("rightcol-open");
    this.reportBrowserLayout();
    // The header's list icon never showed
    // active while the column it toggles was open (header.js/header.css had
    // the `.active` styling but nothing ever set it, and the column also
    // opens from other triggers than that icon, such as the diff pane and
    // a background task's own "View transcript"), so this fires on every
    // open, not just the toggle click.
    (this.cb.onOpenChange ?? (() => {}))(true);
  }

  close() {
    if (!this.isOpen) return;
    this.isOpen = false;
    this.shellEl.classList.remove("rightcol-open");
    this.diffPane.close();
    (this.cb.onOpenChange ?? (() => {}))(false);
  }

  // Only an explicit toggle (the header/title bar
  // icon) is the user's own choice worth remembering: an `open()` fired
  // from elsewhere (the diff pane, the terminal icon, a background task's
  // "View transcript") is this client acting on the user's behalf, not the
  // user saying they want the column open by default from then on.
  toggle() {
    if (this.isOpen) this.close();
    else this.open();
    this.saveOpenPref(this.isOpen);
  }

  rightColPrefKey() {
    return "omnix:rightcol-open";
  }

  // `null` when nothing is remembered yet (a private window, a cleared
  // store, or simply never toggled), so the caller falls back to the width
  // heuristic; wrapped in try/catch since storage can throw or be
  // unavailable.
  loadOpenPref() {
    try {
      const raw = localStorage.getItem(this.rightColPrefKey());
      return raw === null ? null : raw === "1";
    } catch {
      return null;
    }
  }

  saveOpenPref(open) {
    try {
      localStorage.setItem(this.rightColPrefKey(), open ? "1" : "0");
    } catch {
      // A private window or a full quota loses the remembered choice for
      // next time; the toggle still works for the rest of this session.
    }
  }

  // Called once from `app.js` after every region is
  // wired up (this column's own `onOpenChange` callback reaches into
  // `header`, which does not exist at this column's own construction
  // time). The user's own remembered choice always wins once they have
  // toggled the column themselves; otherwise this opens the column by
  // default when the window is wide enough that #main would still be at
  // least ~720px after opening it (the Claude desktop app opens it by default at 1600px),
  // using the same `--sidebar-w`/`--rightcol-w` clamp() shares tokens.css
  // declares, computed here in plain JS since there is no rendered
  // rightcol width to measure while it is still closed.
  applyInitialOpenState() {
    const remembered = this.loadOpenPref();
    if (remembered !== null) {
      if (remembered) this.open();
      return;
    }
    if (this.hasRoomForPane()) this.open();
  }

  // Whether the window is wide enough that #main keeps at least ~720px
  // with this column open (the Claude desktop app opens it at 1600px), from the same
  // `--sidebar-w`/`--rightcol-w` clamp()s tokens.css declares.
  hasRoomForPane() {
    const vw = window.innerWidth;
    const sidebarW = Math.max(200, Math.min(vw * 0.17, 280));
    const rightW = Math.max(260, Math.min(vw * 0.26, 360));
    return vw - sidebarW - rightW >= 720;
  }

  // `rows` is `GET /sessions`'s own rows (docs/omnix.md 4.10, extended with
  // `kind`, `parent`, `state`, `model`, `tokens`, `tool_calls`,
  // `activity`, `started_at`, `ended_at`): a card is drawn for every row
  // with kind `agent` or `command`, plus a top level (`parent` null) session
  // that is running (docs/omnix-desktop.md, "The window", its Right
  // column entry); everything else in that set is either in progress or counts
  // toward "Done N", minus whatever the trash control has cleared from view
  // this session (in memory only, no persistence beyond this running
  // client).
  setSessions(rows, activeSessionId = null) {
    this.rows = rows;
    this.activeSessionId = activeSessionId;
    this.recompute();
  }

  // The header's terminal icon: opens the column on
  // this pane specifically, opening a first tab when the active session has
  // none yet. `cwd` follows `app.js`'s own `sessionCwd(id)`, the same value
  // `header.show` already reads, so the pane's own title bar and a freshly
  // opened pty inherit the session's real working directory.
  setActiveSessionForTerminal(sessionId, cwd) {
    this.terminalPanel.setSession(sessionId, cwd);
  }

  toggleTerminal() {
    this.open();
    if (this.terminalPanel.activeTabs().length === 0) {
      this.terminalPanel.openNewTab();
    } else if (this.terminalPanel.expanded === false) {
      this.terminalPanelEl.scrollIntoView({ block: "nearest" });
    }
  }

  // Forwarded from app.js's document level keydown/paste listeners while
  // the terminal pane is open and has focus (`app.js` decides "has focus"
  // by checking `document.activeElement` is inside `this.terminalPanelEl`,
  // since the pane draws its own DOM rather than a single input element
  // app.js could hold a reference to).
  handleTerminalKeyDown(e) {
    return this.terminalPanel.handleKeyDown(e);
  }

  handleTerminalPaste(e) {
    return this.terminalPanel.handlePaste(e);
  }

  // Shared by `setSessions` and the `omnix:agent-groups` listener:
  // the candidate set is the server's own rows plus every in-transcript
  // Agent group, drawn as one row-shaped object (`groupToRow`) so
  // `isBackgroundCard`/`isInProgress`/`renderCard` need no separate code
  // path for a group that has no session row behind it at all.
  recompute() {
    const merged = [...this.rows, ...this.transcriptGroups.map(groupToRow)];
    const byId = new Map(merged.map((r) => [r.id, r]));
    const candidates = merged.filter((row) => isBackgroundCard(row, this.activeSessionId, byId));
    this.inProgressRows = candidates.filter(isInProgress);
    this.doneRows = candidates.filter((r) => !isInProgress(r) && !this.clearedIds.has(r.id));
    this.doneCount = this.doneRows.length;
    this.renderCards();
  }

  // A card is kept by row id while the fields it
  // draws are the same, so a `session.changed` of an unrelated session
  // touches no node; the hidden Done list is not built until it opens; one
  // shared second ticks every running card's elapsed.
  renderCards() {
    const cards = (this.cards ??= new Map());
    const live = new Map();
    const shown = (rows) => rows.map((row) => {
      const sig = cardSignature(row, this.aborting.has(row.id));
      let entry = cards.get(row.id);
      if (!entry || entry.sig !== sig) entry = { sig, ...this.renderCard(row) };
      live.set(row.id, entry);
      return entry.card;
    });
    sameChildren(this.bgListEl, shown(this.inProgressRows));
    const label = `Done ${this.doneCount} `;
    if (this.bgDoneEl.dataset.label !== label) {
      this.bgDoneEl.dataset.label = label;
      this.bgDoneEl.replaceChildren(document.createTextNode(label), chevronRight());
    }
    this.bgDoneListEl.hidden = !this.doneVisible;
    sameChildren(this.bgDoneListEl, this.doneVisible ? shown(this.doneRows) : []);
    this.cards = live;
    for (const id of this.aborting) if (!live.has(id)) this.aborting.delete(id);
    const ticking = [...live.values()].filter((e) => e.tick);
    if (ticking.length && !this.ticker) {
      this.ticker = setInterval(() => {
        for (const e of this.cards.values()) e.tick?.();
      }, 1000);
    } else if (!ticking.length && this.ticker) {
      clearInterval(this.ticker);
      this.ticker = null;
    }
  }

  // One card, with the fields the Claude desktop app's background tasks
  // panel shows: a kind label, the title, a live elapsed tick, the
  // model with its provider mark, tokens, tool uses, the activity line, and
  // a "View transcript" link.
  renderCard(row) {
    const state = rowState(row);
    const card = document.createElement("div");
    card.className = "bg-card";

    const top = document.createElement("div");
    top.className = "bg-card-top";
    const glyph = document.createElement("span");
    glyph.className = `state-glyph state-${state}`;
    glyph.textContent = stateGlyph(state);
    const kindEl = document.createElement("span");
    kindEl.className = "bg-card-kind";
    kindEl.textContent = kindLabel(row.kind, row.agent);
    const title = document.createElement("span");
    // A `Command` card's title is a shell command, read in mono and wrapped
    // in full rather than truncated the way a session or agent title is.
    title.className = row.kind === "command" ? "bg-card-title bg-card-command" : "bg-card-title";
    title.textContent = row.title ?? row.capability ?? row.id;
    top.append(glyph, kindEl, title);

    // The stop square: `POST /sessions/{id}/abort` is real for any
    // row backed by an actual session id (a child agent is a session row,
    // docs/omnix.md 4.16), so a running agent or command card wires
    // it straight to `api.abort`. A row synthesized from an in-transcript
    // Agent group (`groupToRow`, its id prefixed `agent-group-`) names no
    // session at all (there is nothing on the server to abort), so that
    // one stays disabled and says so, rather than sending an abort call the
    // server would 404.
    if (state === "running" || state === "awaiting") {
      const isRealSession = !String(row.id).startsWith("agent-group-");
      const stop = document.createElement("button");
      stop.type = "button";
      stop.className = "bg-card-stop";
      stop.setAttribute("aria-label", `Stop ${row.title ?? row.id}`);
      stop.innerHTML = '<svg viewBox="0 0 16 16" width="10" height="10"><rect x="3" y="3" width="10" height="10" fill="currentColor"/></svg>';
      if (isRealSession) {
        stop.title = "Stop";
        // A card drawn again while its Stop is out keeps it pressed.
        stop.disabled = this.aborting.has(row.id);
        stop.addEventListener("click", (e) => {
          e.stopPropagation();
          stop.disabled = true;
          this.aborting.add(row.id);
          api.abort(row.id).catch((err) => {
            // A failed Stop draws its card again with the button live.
            console.error(`abort ${row.id} failed`, err);
            this.aborting.delete(row.id);
            stop.disabled = false;
            this.renderCards();
          });
        });
      } else {
        stop.disabled = true;
        stop.title = "This card has no session of its own on the server to abort";
      }
      top.appendChild(stop);
    }
    card.appendChild(top);

    const meta = document.createElement("div");
    meta.className = "bg-card-meta";
    const elapsedEl = document.createElement("span");
    elapsedEl.className = "bg-card-elapsed";
    meta.appendChild(elapsedEl);
    const mark = markElement(row.provider, row.model, 12);
    if (mark) meta.appendChild(mark);
    if (row.model) {
      const modelEl = document.createElement("span");
      modelEl.textContent = row.model;
      meta.appendChild(modelEl);
    }
    if (row.tokens != null) {
      const tokEl = document.createElement("span");
      tokEl.textContent = formatTokens(row.tokens);
      meta.appendChild(tokEl);
    }
    // `cache_read` is a separate sum on the
    // row (docs/omnix.md 4.10), never folded into `tokens`, so it gets its own
    // span rather than inflating the count above it.
    if (row.cache_read != null && row.cache_read > 0) {
      const cachedEl = document.createElement("span");
      cachedEl.textContent = `${formatCount(row.cache_read)} cached`;
      meta.appendChild(cachedEl);
    }
    if (row.tool_calls != null) {
      const toolEl = document.createElement("span");
      toolEl.textContent = `${row.tool_calls} tool use${row.tool_calls === 1 ? "" : "s"}`;
      meta.appendChild(toolEl);
    }
    card.appendChild(meta);

    if (row.activity) {
      const activity = document.createElement("div");
      activity.className = "bg-card-activity";
      activity.textContent = toolDisplayName(row.activity);
      card.appendChild(activity);
    }

    // A child's branch, files and Apply, and its
    // answer's schema state.
    const extras = childCardExtras(row, { flash });
    if (extras) card.appendChild(extras);

    const link = document.createElement("button");
    link.type = "button";
    link.className = "bg-card-link";
    link.textContent = "View transcript";
    link.addEventListener("click", () => (this.cb.onSelectSession ?? (() => {}))(row.id));
    card.appendChild(link);

    const updateElapsed = () => {
      elapsedEl.textContent = formatElapsed(row.started_at, row.ended_at);
    };
    updateElapsed();

    // `tick`, for a card still running, is what the shared second calls.
    return { card, tick: row.ended_at ? null : updateElapsed };
  }

  // --- The browser pane (docs/omnix.md 4.16) ---

  reportBrowserLayout() {
    if (!api.isTauriApp || !this.isOpen) return;
    const rect = this.browserViewportEl.getBoundingClientRect();
    api.browserLayout(rect.left, rect.top, rect.width, rect.height).catch(() => {});
  }

  async newTab(url) {
    const target = url && isAllowedOrigin(url) ? url : null;
    if (api.isTauriApp) {
      if (!target) return;
      try {
        const tab = await api.browserOpen(target);
        if (tab) {
          this.tabs.push(tab);
          this.activeTabId = tab.id;
        }
      } catch (err) {
        console.error("browser_open failed", err);
      }
    } else {
      const id = `tab-${++this.tabCounter}`;
      const start = target ?? "about:blank";
      // Back/Forward always stayed disabled
      // in dev, since only the Tauri side ever tracked navigation history.
      // A per-tab history array here lets them work on the iframe too.
      this.tabs.push({ id, url: start, history: [start], histIndex: 0 });
      this.activeTabId = id;
    }
    this.renderBrowser();
  }

  async selectTab(id) {
    this.activeTabId = id;
    if (api.isTauriApp) {
      try {
        await api.browserSelect(id);
      } catch (err) {
        console.error("browser_select failed", err);
      }
    }
    this.renderBrowser();
  }

  async closeTab(id) {
    if (api.isTauriApp) {
      try {
        await api.browserClose(id);
      } catch (err) {
        console.error("browser_close failed", err);
      }
    }
    this.tabs = this.tabs.filter((t) => t.id !== id);
    if (this.activeTabId === id) {
      this.activeTabId = this.tabs[this.tabs.length - 1]?.id ?? null;
    }
    this.renderBrowser();
  }

  async navigateActive(url) {
    if (!isAllowedOrigin(url)) {
      this.urlInput.classList.add("invalid");
      return;
    }
    this.urlInput.classList.remove("invalid");
    if (!this.activeTabId) {
      await this.newTab(url);
      return;
    }
    if (api.isTauriApp) {
      try {
        await api.browserNavigate(this.activeTabId, url);
      } catch (err) {
        console.error("browser_navigate failed", err);
        return;
      }
    }
    const tab = this.tabs.find((t) => t.id === this.activeTabId);
    if (tab) {
      tab.url = url;
      if (!api.isTauriApp && tab.history) {
        tab.history = tab.history.slice(0, tab.histIndex + 1);
        tab.history.push(url);
        tab.histIndex = tab.history.length - 1;
      }
    }
    this.renderBrowser();
  }

  async goBack() {
    if (api.isTauriApp) {
      await api.browserBack().catch(() => {});
      return;
    }
    const tab = this.tabs.find((t) => t.id === this.activeTabId);
    if (!tab?.history || tab.histIndex <= 0) return;
    tab.histIndex -= 1;
    tab.url = tab.history[tab.histIndex];
    this.renderBrowser();
  }

  async goForward() {
    if (api.isTauriApp) {
      await api.browserForward().catch(() => {});
      return;
    }
    const tab = this.tabs.find((t) => t.id === this.activeTabId);
    if (!tab?.history || tab.histIndex >= tab.history.length - 1) return;
    tab.histIndex += 1;
    tab.url = tab.history[tab.histIndex];
    this.renderBrowser();
  }

  async reloadActive() {
    if (api.isTauriApp) await api.browserReload().catch(() => {});
    else this.renderBrowser();
  }

  renderBrowser() {
    this.tabStripEl.innerHTML = "";
    for (const tab of this.tabs) {
      const tabEl = document.createElement("div");
      tabEl.className = "tab" + (tab.id === this.activeTabId ? " active" : "");
      const label = document.createElement("span");
      label.className = "tab-label";
      // The tab label was the raw URL,
      // where a real browser shows the page's own title. `tab.title` is
      // read from the same-origin iframe's document once it loads (dev
      // mode only, see the iframe's `load` handler below); the Tauri side
      // may set it directly on the tab it hands back. A cross-origin page
      // (almost always true for a launched dev server on its own port)
      // falls back to the host, still more readable than the full URL.
      label.textContent = tab.title || hostOf(tab.url) || "New tab";
      const close = iconButton("close", "Close tab");
      close.classList.add("tab-close");
      close.addEventListener("click", (e) => {
        e.stopPropagation();
        this.closeTab(tab.id);
      });
      tabEl.append(label, close);
      tabEl.addEventListener("click", () => this.selectTab(tab.id));
      this.tabStripEl.appendChild(tabEl);
    }
    if (this.tabs.length === 0) {
      const empty = document.createElement("div");
      empty.className = "tab";
      empty.textContent = "New tab";
      this.tabStripEl.appendChild(empty);
    }
    const addTab = iconButton("plus-small", "New tab");
    addTab.addEventListener("click", () => this.newTab());
    this.tabStripEl.appendChild(addTab);

    const activeTab = this.tabs.find((t) => t.id === this.activeTabId) ?? null;
    if (!api.isTauriApp && activeTab?.history) {
      this.backBtn.disabled = activeTab.histIndex <= 0;
      this.forwardBtn.disabled = activeTab.histIndex >= activeTab.history.length - 1;
    } else {
      this.backBtn.disabled = !activeTab;
      this.forwardBtn.disabled = !activeTab;
    }
    this.reloadBtn.disabled = !activeTab;
    if (document.activeElement !== this.urlInput) {
      this.urlInput.value = activeTab?.url ?? "";
    }

    this.browserViewportEl.innerHTML = "";
    if (!api.isTauriApp && activeTab) {
      const iframe = document.createElement("iframe");
      iframe.className = "browser-frame";
      iframe.title = "dev mode: iframe stand-in for the Tauri child webview";
      iframe.src = activeTab.url;
      iframe.addEventListener("load", () => {
        // Only readable when the iframe's
        // page happens to share this page's own origin; cross-origin
        // access throws, which is the common case for a launched dev
        // server on its own port, so the tab label keeps its host fallback.
        try {
          const title = iframe.contentDocument?.title;
          if (title && activeTab.title !== title) {
            activeTab.title = title;
            this.renderBrowser();
          }
        } catch {
          // Cross-origin: nothing to read, keep the host fallback.
        }
      });
      this.browserViewportEl.appendChild(iframe);
    }
  }

  // --- The Servers rows' Start control ---

  async startServer(entry, dotEl, playEl) {
    dotEl.className = "server-status starting";
    playEl.disabled = true;
    try {
      const tab = await api.launchStart(entry.name, this.currentCwd ?? "");
      this.serverStatus.set(entry.name, "running");
      this.serverErrors.delete(entry.name);
      if (tab?.log) this.serverLogs.set(entry.name, tab.log);
      this.renderServerRows();
      dotEl.className = "server-status running";
      playEl.textContent = "■";
      playEl.title = "Stop";
      if (!api.isTauriApp && tab?.url) {
        await this.newTab(tab.url);
      } else if (api.isTauriApp) {
        this.tabs = await api.browserTabs();
        this.activeTabId = this.tabs[this.tabs.length - 1]?.id ?? this.activeTabId;
        this.renderBrowser();
      }
      this.open();
    } catch (err) {
      // `launch_start` names the log even when it fails (a command that
      // exited, a port that never answered), so the row says why and keeps
      // Open log for the output that explains it.
      console.error(`launch_start ${entry.name} failed`, err);
      this.serverStatus.set(entry.name, "error");
      this.serverErrors.set(entry.name, err?.message ?? String(err));
      if (err?.log) this.serverLogs.set(entry.name, err.log);
      dotEl.className = "server-status error";
      this.renderServerRows();
    } finally {
      playEl.disabled = false;
    }
  }

  async stopServer(entry, dotEl, playEl) {
    playEl.disabled = true;
    try {
      await api.launchStop(entry.name);
    } catch (err) {
      console.error(`launch_stop ${entry.name} failed`, err);
    }
    this.serverStatus.set(entry.name, "idle");
    this.serverErrors.delete(entry.name);
    dotEl.className = "server-status idle";
    playEl.textContent = "▶";
    playEl.title = "Start";
    playEl.disabled = false;
    this.renderServerRows();
  }

  // `cwd` is the active session's own working directory, or null; reads
  // `.claude/launch.json` through Tauri when possible, otherwise falls back
  // to the fake server's canned list in dev mode, and to the empty state
  // with no cwd at all.
  async setServersForCwd(cwd) {
    this.currentCwd = cwd;
    let entries = await launchConfig(cwd);
    // A switch made while this one was asked owns the list now.
    if (this.currentCwd !== cwd) return;
    if (entries == null) entries = [];
    this.serverEntries = entries;
    this.serversExpanded = false;
    this.renderServerRows();
  }

  renderServerRows() {
    const entries = this.serverEntries ?? [];
    this.serverRowsEl.innerHTML = "";
    this.serverEmptyEl.hidden = entries.length > 0;
    const shown = this.serversExpanded ? entries : entries.slice(0, 5);
    for (const entry of shown) {
      const row = document.createElement("div");
      row.className = "server-row";
      const dot = document.createElement("span");
      dot.className = `server-status ${this.serverStatus.get(entry.name) ?? "idle"}`;
      const name = document.createElement("span");
      name.className = "server-name";
      name.textContent = entry.name;
      const port = document.createElement("span");
      port.className = "server-port";
      port.textContent = entry.port != null ? `:${entry.port}` : "";
      const play = document.createElement("button");
      play.type = "button";
      play.className = "server-play";
      const running = this.serverStatus.get(entry.name) === "running";
      play.textContent = running ? "■" : "▶";
      play.title = running ? "Stop" : "Start";
      play.addEventListener("click", () => {
        if (this.serverStatus.get(entry.name) === "running") {
          this.stopServer(entry, dot, play);
        } else {
          this.startServer(entry, dot, play);
        }
      });
      row.append(dot, name, port);
      const failed = this.serverErrors.get(entry.name);
      if (failed) {
        const why = document.createElement("span");
        why.className = "server-error";
        why.textContent = failed;
        why.title = failed;
        row.appendChild(why);
      }
      // The command runs with no console, so its output is in a log file
      // (`commands::launch_open_log` opens it with the OS); shown once a
      // start has named one, failed starts included, and kept after a stop
      // to read what happened.
      const log = this.serverLogs.get(entry.name);
      if (log) {
        const openLog = document.createElement("button");
        openLog.type = "button";
        openLog.className = "server-log";
        openLog.textContent = "Open log";
        openLog.title = log;
        openLog.addEventListener("click", () => {
          api.launchOpenLog(entry.name).catch((err) => {
            console.error(`launch_open_log ${entry.name} failed`, err);
            this.serverErrors.set(entry.name, err?.message ?? String(err));
            this.renderServerRows();
          });
        });
        row.appendChild(openLog);
      }
      row.appendChild(play);
      this.serverRowsEl.appendChild(row);
    }
    // This control stays and says so once every row already fits, rather than
    // disappearing: it is always shown, disabled with a title when there is
    // nothing more to reveal.
    const seeAll = document.createElement("button");
    seeAll.type = "button";
    seeAll.className = "server-see-all";
    if (entries.length <= 5) {
      seeAll.textContent = "See all";
      seeAll.disabled = true;
      seeAll.title = "Every server is already shown";
    } else if (this.serversExpanded) {
      seeAll.textContent = "Show fewer";
      seeAll.addEventListener("click", () => {
        this.serversExpanded = false;
        this.renderServerRows();
      });
    } else {
      seeAll.textContent = `See all (${entries.length})`;
      seeAll.addEventListener("click", () => {
        this.serversExpanded = true;
        this.renderServerRows();
      });
    }
    this.serverRowsEl.appendChild(seeAll);
  }
}

// The candidate set for a Background tasks card (docs/omnix.md 4.16): a
// child agent or command row, or a top level session that is running and is
// not the active one (the session someone is
// already looking at is not "background" to them, no matter its state).
// Every field `renderCard` draws, so an equal signature means an equal card.
function cardSignature(row, aborting) {
  return JSON.stringify([
    row.id, row.kind, row.agent, row.title, row.capability, rowState(row), row.provider, row.model,
    row.tokens, row.cache_read, row.tool_calls, row.activity, row.started_at, row.ended_at, aborting,
    childSignature(row),
  ]);
}

// Puts `kids` in `el` in order, touching nothing when they already are.
// Puts `kids` in `el` in order, moving as few nodes as it can: the longest
// run already in order stays where it is and the rest move around it. A
// card holding the focus is always in that run, so it never moves (a
// moved node loses the focus).
function sameChildren(el, kids) {
  const want = new Map(kids.map((kid, i) => [kid, i]));
  for (const child of [...el.children]) if (!want.has(child)) child.remove();
  const now = [...el.children];
  const focus = globalThis.document?.activeElement;
  const pinned = now.findIndex((child) => focus && child.contains?.(focus));
  const order = now.map((child) => want.get(child));
  let stay;
  if (pinned < 0) {
    stay = rising(order.map((v, i) => [v, i]));
  } else {
    const at = order[pinned];
    stay = [
      ...rising(order.slice(0, pinned).map((v, i) => [v, i]).filter(([v]) => v < at)),
      pinned,
      ...rising(order.slice(pinned + 1).map((v, i) => [v, i + pinned + 1]).filter(([v]) => v > at)),
    ];
  }
  const kept = new Set(stay.map((i) => now[i]));
  let next = null;
  for (let i = kids.length - 1; i >= 0; i -= 1) {
    const kid = kids[i];
    if (!kept.has(kid)) el.insertBefore(kid, next);
    next = kid;
  }
}

// The positions of the longest strictly rising run of `pairs` ([value,
// position]), in order.
function rising(pairs) {
  const best = pairs.map(() => 1);
  const prev = pairs.map(() => -1);
  pairs.forEach(([v], i) => {
    for (let j = 0; j < i; j += 1) {
      if (pairs[j][0] < v && best[j] + 1 > best[i]) {
        best[i] = best[j] + 1;
        prev[i] = j;
      }
    }
  });
  let at = best.indexOf(Math.max(0, ...best));
  const out = [];
  while (at >= 0) {
    out.unshift(pairs[at][1]);
    at = prev[at];
  }
  return out;
}

// An agent or command belongs to the session a person is looking at when
// the active session is among its ancestors; another project's agents are
// not this panel's business (every session's children
// once showed here, with the chip and the panel disagreeing). `rows` is the full list,
// so the walk can follow `parent` through a grandchild.
function isBackgroundCard(row, activeSessionId, byId = new Map()) {
  const kind = row.kind ?? "session";
  if (kind === "agent" || kind === "command") {
    if (activeSessionId == null) return true;
    let parent = row.parent ?? null;
    for (let depth = 0; parent != null && depth < 8; depth += 1) {
      if (parent === activeSessionId) return true;
      parent = byId.get(parent)?.parent ?? null;
    }
    return false;
  }
  if (row.id === activeSessionId) return false;
  return kind === "session" && (row.parent ?? null) == null && rowState(row) === "running";
}

// A transcript.js Agent group, drawn as a row-shaped object: `kind
// Agent`, the description as the title, elapsed from `startedAt` to
// `endedAt` (or now, still ticking), `tool_calls` from the group's own row
// count, and `activity` from the last grouped row's verb and chip, the same
// "verb chip" a folded tool-call line itself reads. `agent` is the call's
// `subagent_type`, so the card reads `Agent · <type>` as a spawn_agent
// child's row does.
export function groupToRow(g) {
  return {
    id: `agent-group-${g.id}`,
    kind: "agent",
    agent: g.subagentType ?? null,
    title: g.description,
    started_at: new Date(g.startedAt).toISOString(),
    ended_at: g.endedAt != null ? new Date(g.endedAt).toISOString() : null,
    tool_calls: g.rowCount,
    activity: g.lastChip ? `${toolDisplayName(g.lastVerb)} ${g.lastChip}` : toolDisplayName(g.lastVerb),
    state: g.done ? "done" : "running",
  };
}

function isInProgress(row) {
  const state = rowState(row);
  return state === "running" || state === "awaiting";
}

// Falls back to the `awaiting`/`running` booleans when a row
// carries no `state` field (a server that does not send one, or a fixture
// that does not set it): the same precedence docs/omnix.md 4.16 gives the real
// field, running then awaiting then idle/done.
function rowState(row) {
  if (row.state) return row.state;
  if (row.awaiting) return "awaiting";
  if (row.running) return "running";
  return "idle";
}

function stateGlyph(state) {
  switch (state) {
    case "running":
      return "●";
    case "awaiting":
      return "?";
    case "error":
      return "!";
    default:
      return "○";
  }
}

// A typed child names its agent type after the kind (the row's
// `agent`), as Codex labels a thread with its role.
export function kindLabel(kind, agent) {
  if (kind === "agent") return agent ? `Agent · ${agent}` : "Agent";
  if (kind === "command") return "Command";
  return "Session";
}

function formatTokens(tokens) {
  if (tokens >= 1000) return `${Math.round(tokens / 1000)}k tokens`;
  return `${tokens} tokens`;
}

// The bare count `formatTokens` above rounds to, with no " tokens" suffix,
// for the cached span, which names its own
// unit ("cached") rather than reusing that one.
function formatCount(n) {
  if (n >= 1000) return `${Math.round(n / 1000)}k`;
  return `${n}`;
}

// With no hour unit, an hour long run read as
// "2002m51s" instead of the vendors' own cards ("13min 37s", "2h 04m"): an
// hour or more drops to hours and two digit minutes, under an hour to
// minutes and seconds, under a minute to seconds alone.
function formatElapsed(startedAt, endedAt) {
  const start = startedAt ? Date.parse(startedAt) : NaN;
  if (Number.isNaN(start)) return "";
  const end = endedAt ? Date.parse(endedAt) : Date.now();
  const secs = Math.max(0, Math.floor((end - start) / 1000));
  const h = Math.floor(secs / 3600);
  const m = Math.floor((secs % 3600) / 60);
  const s = secs % 60;
  if (h > 0) return `${h}h ${String(m).padStart(2, "0")}m`;
  if (m > 0) return `${m}min ${s}s`;
  return `${s}s`;
}

// The tab label's fallback when there is no
// same-origin title to read, `host:port` rather than the full URL.
function hostOf(url) {
  try {
    return new URL(url).host;
  } catch {
    return url;
  }
}

// Mirrors `browser.rs::allowed_origin` on the Rust side: only http, https
// and localhost origins ever load in the pane (see above), checked here too so
// the URL field never even tries a disallowed address, in the app or in dev
// mode's iframe alike.
function isAllowedOrigin(raw) {
  if (!raw) return false;
  const match = /^https?:\/\/([^/?#]+)/i.exec(raw);
  if (!match) return false;
  const authority = match[1].split("@").pop();
  // Mirrors `browser.rs::allowed_origin`: an IPv6 host (`[::1]:9000`) is
  // itself colon-separated, so it is unwrapped by its own `]`, not by
  // splitting on the first colon the way a v4 host or a name is.
  let host;
  if (authority.startsWith("[")) {
    const end = authority.indexOf("]");
    host = end === -1 ? "" : authority.slice(1, end);
  } else {
    host = authority.split(":")[0];
  }
  return host === "localhost" || host === "127.0.0.1" || host === "::1" || host.endsWith(".localhost");
}

// Every panel's title bar holds an expand control (grows the panel to
// fill the column, the same idea terminal.js's own `toggleExpand` already
// uses for its pane) and a close control (each panel carries its own
// close icon, as in the Claude desktop app, and the right column needs at
// least one visible close control since below 1000px the fixed overlay can
// otherwise cover the header's only toggle). Both are optional so a caller
// that builds its own header (the diff pane) can still get the same
// expand/close behaviour wired onto markup it owns.
export function panel(title, { onExpand, onClose } = {}) {
  const el = document.createElement("div");
  el.className = "rightcol-panel";
  const header = document.createElement("div");
  header.className = "panel-header";
  const label = document.createElement("span");
  label.className = "panel-title";
  label.textContent = title;
  header.appendChild(label);
  const actions = document.createElement("span");
  actions.className = "panel-header-actions";
  if (onExpand) {
    // Named for its pane, as the terminal's is, and relabelled while
    // expanded.
    const pane = /\bpane$/i.test(title.trim()) ? title.trim() : `the ${title.trim()} pane`;
    const expand = iconButton("expand", `Expand ${pane}`);
    expand.addEventListener("click", () => {
      const expanded = el.classList.toggle("panel-expanded");
      const label = `${expanded ? "Restore" : "Expand"} ${pane}`;
      expand.title = label;
      expand.setAttribute("aria-label", label);
      onExpand(expanded);
    });
    actions.appendChild(expand);
  }
  if (onClose) {
    const close = iconButton("close", "Close");
    close.classList.add("panel-close");
    close.addEventListener("click", onClose);
    actions.appendChild(close);
  }
  header.appendChild(actions);
  const body = document.createElement("div");
  body.className = "panel-body";
  el.append(header, body);
  return { el, header, body };
}

function iconButton(name, label) {
  const b = document.createElement("button");
  b.type = "button";
  b.className = "icon-button";
  b.setAttribute("aria-label", label);
  b.title = label;
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("width", "14");
  svg.setAttribute("height", "14");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.4");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  const paths = {
    trash: '<path d="M3 5h10M6.5 5V3.5h3V5M4.5 5v8.5h7V5"/>',
    "plus-small": '<path d="M8 4v8M4 8h8"/>',
    "chevron-left": '<path d="M10 3.5 6 8l4 4.5"/>',
    "chevron-right": '<path d="M6 3.5 10 8l-4 4.5"/>',
    reload: '<path d="M13 8A5 5 0 1 1 11.5 4.3M13 3v3.5H9.5"/>',
    close: '<path d="M4 4l8 8M12 4l-8 8"/>',
    expand: '<path d="M6 3H3v3M10 3h3v3M6 13H3v-3M10 13h3v-3"/>',
    "chevron-down": '<path d="M4 6l4 4 4-4"/>',
  };
  svg.innerHTML = paths[name] ?? "";
  b.appendChild(svg);
  return b;
}

function chevronRight() {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("width", "12");
  svg.setAttribute("height", "12");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.4");
  svg.innerHTML = '<path d="M6 3.5 10 8l-4 4.5"/>';
  return svg;
}

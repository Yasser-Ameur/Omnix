// Thread header (Claude/Codex, matched against the Claude desktop app): a
// folder icon plus the session title, a chevron menu next to the title
// (Rename edits the title in place, the `POST /sessions/{id}/
// rename`; Fork, the `POST /sessions/{id}/fork` of the whole
// log; Copy session ID; Delete, as the sidebar row's menu), a project
// chip (the cwd's own folder name) and Claude's branch pill after it when
// git info exists, then a right icon cluster: terminal
// (toggles the terminal pane), diff (toggles the review pane in the right
// column), browser (toggles the whole right column, which holds the
// Servers/browser panel) and more (a small menu: Copy as Markdown, Export as
// Markdown). Each of
// the diff/browser/terminal icons fills with the accent while its own pane
// is open, matching the Claude desktop app's active terminal icon.
//
// The header carries no model label, session cost or route: the model is
// the composer's own model chip, and the route is in that chip's popover.
// With nothing else competing for width, `.thread-title` keeps an ellipsis
// at the 800px break instead of collapsing to 0px.
//
// Builds its own DOM into the mount point, since index.html carries only
// `<div id="header"></div>`.

import { gitInfo } from "./api.js";
import { inlineRename, renameSeed, rowTitle } from "./rename.js";
import { buildMenu, placeMenu, sessionActions } from "./menu.js";
import { mountPluginSlot } from "./plugins.js";
import { sandboxChip } from "./sandbox.js";
import { ApplyButton, projectCwd } from "./agents.js";
import { flash } from "./notice.js";
import { withFlags } from "./sidebar-state.js";

// The least time between two git asks for one folder.
const GIT_EVERY_MS = 2000;

export class Header {
  // `onOpenDiff` (toggles the diff pane), `onToggleRightCol`,
  // `onToggleSidebar`, `onToggleTerminal`, `onRename(id,
  // title)` (a promise the header waits on), `onFork(id)`
  // (opens the fork selected), `onDelete(id)` (opens the
  // sidebar's delete dialog), `onShare(how)` (`copy` or `export`, the
  // transcript as Markdown), `onSetFlag(id, verb)` and `onUsage(id)` (Pin,
  // Archive and Usage): all optional.
  constructor(el, { onOpenDiff, onToggleRightCol, onToggleSidebar, onToggleTerminal, onRename, onFork, onDelete, onShare, onBranch, onSetFlag, onUsage } = {}) {
    this.el = el;
    // The branch git names for the folder on screen, whenever it changes.
    this.onBranch = onBranch ?? (() => {});
    this.onOpenDiff = onOpenDiff ?? (() => {});
    this.onToggleRightCol = onToggleRightCol ?? (() => {});
    this.onToggleSidebar = onToggleSidebar ?? (() => {});
    this.onToggleTerminal = onToggleTerminal ?? (() => {});
    this.onRename = onRename ?? (async () => {});
    this.onFork = onFork ?? (() => {});
    this.onDelete = onDelete ?? (() => {});
    this.onShare = onShare ?? (() => {});
    this.onSetFlag = onSetFlag ?? null;
    this.onUsage = onUsage ?? null;
    this.renameBox = null;
    this.shownRow = null;
    this.row = null;
    this.rowId = null;
    this.cwd = null;
    // git_info's last answer and when it was asked, per folder.
    this.gitCache = new Map();
    this.gitAskedAt = new Map();
    this.gitTimer = null;
    this.diffStatEl = null;
    this.branchEl = null;
    this.titleEl = null;
    this.openMenu = null;
    this.onOutside = (e) => {
      if (this.openMenu && !this.openMenu.wrap.contains(e.target)) this.closeMenu();
    };
    this.build();
  }

  /// Mirrors `TitleBar.closeIfOpen`: returns `true` when this header's own
  /// title menu was open and is now closed, so app.js's single ordered
  /// Escape handler stops here.
  closeIfOpen() {
    if (!this.openMenu) return false;
    this.closeMenu();
    return true;
  }

  closeMenu({ restoreFocus = false } = {}) {
    if (!this.openMenu) return;
    const { button, dropdown } = this.openMenu;
    dropdown.remove();
    button.setAttribute("aria-expanded", "false");
    this.openMenu = null;
    document.removeEventListener("mousedown", this.onOutside);
    if (restoreFocus) button.focus();
  }

  // `button` positions the menu (`menu.js`, the sidebar row's own menu);
  // the dropdown itself is appended to the header root and positioned
  // `fixed` rather than nested under the button, since `.header-left`
  // clips overflow for the title's own text ellipsis and would otherwise
  // cut the menu off.
  openMenuFor(button, items) {
    if (this.openMenu?.button === button) {
      this.closeMenu();
      return;
    }
    this.closeMenu();
    const dropdown = buildMenu(items, {
      label: button.getAttribute("aria-label"),
      close: (restoreFocus) => this.closeMenu({ restoreFocus }),
    });
    dropdown.style.position = "fixed";
    this.el.appendChild(dropdown);
    button.setAttribute("aria-expanded", "true");
    this.openMenu = { wrap: this.el, button, dropdown };
    placeMenu(dropdown, { button });
    setTimeout(() => document.addEventListener("mousedown", this.onOutside), 0);
  }

  build() {
    this.el.innerHTML = "";
    this.row = document.createElement("div");
    this.row.className = "header-row";

    const left = document.createElement("div");
    left.className = "header-left";
    left.appendChild(folderIcon());
    this.titleEl = document.createElement("span");
    this.titleEl.className = "thread-title";
    left.appendChild(this.titleEl);

    // The title's own chevron menu: Rename swaps the title for a
    // text box in place; copying the session id is the id
    // every route in the contract keys on.
    const titleMenuWrap = document.createElement("div");
    titleMenuWrap.className = "title-menu-wrap";
    this.titleChevronEl = iconButton("chevron-down", "Session actions");
    this.titleChevronEl.classList.add("title-chevron");
    this.titleChevronEl.setAttribute("aria-haspopup", "menu");
    this.titleChevronEl.addEventListener("click", () =>
      this.openMenuFor(
        this.titleChevronEl,
        // The same Delete as the sidebar row's menu, through its dialog;
        // Pin, Archive and Usage before it.
        withFlags(
          sessionActions(this.rowId, !!this.shownRow?.running, {
            rename: () => this.startRename(),
            fork: () => this.onFork(this.rowId),
            remove: () => this.onDelete(this.rowId),
          }),
          this.shownRow,
          { setFlag: this.onSetFlag, usage: this.onUsage },
        ),
      ),
    );
    titleMenuWrap.appendChild(this.titleChevronEl);
    left.appendChild(titleMenuWrap);

    // The project chip: the cwd's own folder name, the same label
    // the sidebar's project header already shows for this session's group.
    this.projectChipEl = document.createElement("span");
    this.projectChipEl.className = "project-chip";
    this.projectChipEl.hidden = true;
    left.appendChild(this.projectChipEl);

    this.branchEl = document.createElement("span");
    this.branchEl.className = "branch-pill";
    this.branchEl.hidden = true;
    left.appendChild(this.branchEl);


    const right = document.createElement("div");
    right.className = "header-right";

    // The mode the session's commands run under and how
    // much of it this platform enforces, the reason as its title. On the
    // right, before the icons, so the title keeps the left side's width.
    this.sandboxEl = document.createElement("span");
    this.sandboxEl.className = "sandbox-chip";
    this.sandboxEl.hidden = true;

    // Terminal: opens the right column on its terminal
    // pane, matching the Claude desktop app's active fill while at least one tab is open
    // for the active session (`setTerminalActive`, wired from rightcol.js's
    // own `onTerminalOpenChange`).
    const terminalBtn = iconButton("terminal", "Terminal");
    terminalBtn.addEventListener("click", () => this.onToggleTerminal());
    this.terminalBtnEl = terminalBtn;

    // A plain toggle for the review pane: the branch bar above the
    // composer shows the "+N -N" totals, which here would overflow the
    // 20px icon-button width under the browser toggle.
    this.diffStatEl = document.createElement("button");
    this.diffStatEl.type = "button";
    this.diffStatEl.className = "icon-button header-icon diff-stat";
    this.diffStatEl.setAttribute("aria-label", "Toggle the diff review pane");
    this.diffStatEl.title = "Diff";
    this.diffStatEl.appendChild(diffIcon());
    this.diffStatEl.addEventListener("click", () => this.onOpenDiff());

    const browserToggle = iconButton("browser", "Toggle the browser pane");
    browserToggle.addEventListener("click", () => this.onToggleRightCol());
    this.browserToggleEl = browserToggle;

    const moreWrap = document.createElement("div");
    moreWrap.className = "title-menu-wrap";
    const moreBtn = iconButton("more", "More");
    moreBtn.addEventListener("click", () =>
      // The transcript as Markdown, copied or saved
      // to a file. No share link: the server is not reachable from the internet.
      this.openMenuFor(moreBtn, [
        { label: "Copy as Markdown", run: () => this.onShare("copy") },
        { label: "Export as Markdown", run: () => this.onShare("export") },
      ]),
    );
    moreWrap.appendChild(moreBtn);

    // Plugin header actions sit after the core icons, before
    // the "more" menu, so none reads as a core control.
    const pluginActions = mountPluginSlot("header", document.createElement("span"));
    // `Apply to <base>` for a worktree session.
    this.apply = new ApplyButton({ flash });
    right.append(this.apply.el, this.sandboxEl, terminalBtn, this.diffStatEl, browserToggle, pluginActions, moreWrap);
    this.row.append(left, right);

    this.el.append(this.row);
  }

  // Tint the browser icon with the accent
  // while the right column is open, as Claude's globe icon does.
  setRightColActive(active) {
    this.browserToggleEl.classList.toggle("active", active);
  }

  // Fired from `rightcol.js`'s diff pane open/close (wired in app.js), so
  // the header's own diff icon fills with the accent exactly while that
  // pane is on screen, matching the terminal icon's active fill in the Claude desktop app.
  setDiffActive(active) {
    this.diffStatEl.classList.toggle("active", active);
  }

  // Filled while the active session has at least one
  // open terminal tab.
  setTerminalActive(active) {
    this.terminalBtnEl.classList.toggle("active", active);
  }

  /// The title becomes `rename.js`'s box, "Session title",
  /// seeded with the label the title shows (the sidebar row's own
  /// `renameSeed`, so an untitled session opens with its capability, a
  /// derived title without its ellipsis, and saving that unchanged sends
  /// nothing) and as wide as the title was, its text on the title's own
  /// spot, so opening it moves nothing else.
  startRename() {
    if (!this.rowId || this.renameBox) return;
    const id = this.rowId;
    const width = this.titleEl.getBoundingClientRect().width;
    const box = inlineRename({
      original: this.shownRow ? renameSeed(this.shownRow) : "",
      className: "thread-title-input",
      onSave: (title) => this.onRename(id, title),
      onClose: (saved) => {
        if (this.renameBox !== box) return;
        this.renameBox = null;
        const hadFocus = box.el.contains(document.activeElement);
        box.el.remove();
        this.titleEl.hidden = false;
        this.sandboxEl.hidden = !sandboxChip(this.shownRow?.sandbox);
        if (saved && this.rowId === id) {
          this.titleEl.textContent = saved;
          this.shownRow = { ...this.shownRow, title: saved };
        }
        if (hadFocus || document.activeElement === document.body) this.titleChevronEl.focus();
      },
    });
    // The box's padding and border (5px a side) hang outside the title's
    // own span through negative margins (header.css). It opens at the
    // title's width, so nothing moves, then grows with what is typed; its
    // flex shrink stops it at the free width before the chips.
    const floor = Math.max(120, width + 10);
    box.el.style.width = `${floor}px`;
    box.input.addEventListener("input", () => {
      box.el.style.width = `${Math.max(floor, textWidth(box.input) + 10)}px`;
    });
    this.renameBox = box;
    this.titleEl.hidden = true;
    // The sandbox chip steps aside while the title is edited, so the box
    // has the width it had before the chip existed.
    this.sandboxEl.hidden = true;
    this.titleEl.after(box.el);
    box.open();
  }

  async show(row, cwd) {
    // Another session on screen ends an edit of the last one, unsaved.
    if (this.renameBox && row?.id !== this.rowId) this.renameBox.finish(false);
    this.shownRow = row ?? null;
    this.el.title = row?.id ?? "";
    this.rowId = row?.id ?? null;
    const sameFolder = (cwd ?? null) === this.cwd;
    this.cwd = cwd ?? null;
    this.titleEl.textContent = row ? rowTitle(row) : "";
    this.apply.update(row);
    const chip = sandboxChip(row?.sandbox);
    this.sandboxEl.hidden = !chip || !!this.renameBox;
    if (chip) {
      this.sandboxEl.textContent = chip.text;
      this.sandboxEl.title = chip.title;
      this.sandboxEl.dataset.enforcement = chip.enforcement;
    }
    if (cwd) {
      // A worktree session's project is the checkout its worktree came
      // from; its title names the worktree.
      this.projectChipEl.textContent = projectName(row?.worktree ? projectCwd(row) : cwd);
      this.projectChipEl.title = cwd;
      this.projectChipEl.hidden = false;
    } else {
      this.projectChipEl.hidden = true;
    }
    // Git is asked again for the same folder at most once
    // every 2 s (a `session.changed` of the open session or a turn's end
    // asks; the last ask in a burst still runs), so a checkout by the agent
    // or in the terminal shows; another folder shows what git said for it
    // last at once and asks again behind it. The pill stays while git is
    // asked, so the header never jumps.
    if (sameFolder) {
      this.refreshGit();
      return;
    }
    this.paintBranch(cwd ? this.gitCache.get(cwd) : undefined);
    await this.refreshGit(true);
  }

  // Asks git for the folder on screen, `force` past the 2 s floor (a
  // folder change).
  refreshGit(force = false) {
    const cwd = this.cwd;
    if (!cwd) return Promise.resolve();
    const wait = (this.gitAskedAt.get(cwd) ?? -Infinity) + GIT_EVERY_MS - Date.now();
    if (!force && wait > 0) {
      this.gitTimer ??= setTimeout(() => {
        this.gitTimer = null;
        this.refreshGit();
      }, wait);
      return Promise.resolve();
    }
    this.gitAskedAt.set(cwd, Date.now());
    return gitInfo(cwd).then(
      (info) => {
        this.gitCache.set(cwd, info);
        // A later `show` for another folder already owns the pill.
        if (this.cwd === cwd) this.paintBranch(info);
      },
      (err) => console.error("git_info failed", err),
    );
  }

  paintBranch(info) {
    const branch = info?.branch ?? null;
    const changed = branch !== this.branch;
    this.branch = branch;
    this.branchEl.textContent = branch ?? "";
    this.branchEl.title = info?.worktree ?? "";
    this.branchEl.hidden = !info;
    if (changed) this.onBranch(branch);
  }

  // The header shows no model, route or session cost: the model is the
  // composer's own chip, whose popover shows the route and the skipped
  // candidates.
}

function projectName(cwd) {
  const parts = String(cwd).split(/[\\/]+/).filter(Boolean);
  return parts.length ? parts[parts.length - 1] : cwd;
}

function folderIcon() {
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
  svg.innerHTML = '<path d="M2.5 4.5h4l1.5 1.5h5.5v6.5h-11z"/>';
  svg.classList.add("folder-icon");
  return svg;
}

// The diff toggle's icon: a small file outline (the changed file) with a plus/minus
// mark beside it, the same "file with a delta" shape Claude/Codex use for a
// diff toggle, unambiguous even at 15px, and still a single monochrome
// stroke so it matches every other header icon.
function diffIcon() {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("width", "15");
  svg.setAttribute("height", "15");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.3");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  svg.innerHTML =
    '<path d="M3 2.5h5l2.5 2.5v8.5h-7.5z"/><path d="M3.5 8h4"/><path d="M12 8.5v3M10.5 10h3"/>';
  return svg;
}

function iconButton(name, label) {
  const b = document.createElement("button");
  b.type = "button";
  b.className = "icon-button header-icon";
  b.setAttribute("aria-label", label);
  b.title = label;
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("width", "15");
  svg.setAttribute("height", "15");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.4");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  const paths = {
    more: '<circle cx="4" cy="8" r="1" fill="currentColor" stroke="none"/><circle cx="8" cy="8" r="1" fill="currentColor" stroke="none"/><circle cx="12" cy="8" r="1" fill="currentColor" stroke="none"/>',
    "chevron-down": '<path d="M4 6l4 4 4-4"/>',
    terminal: '<rect x="2" y="3" width="12" height="10" rx="1.5"/><path d="M5 6.5 7.5 8.5 5 10.5M9 10.5h2.5"/>',
    browser: '<rect x="2" y="3.5" width="12" height="9" rx="1.5"/><path d="M2 6.5h12"/>',
  };
  svg.innerHTML = paths[name] ?? "";
  b.appendChild(svg);
  return b;
}

// The width an input's text takes in its own font, one canvas reused.
let measure;
function textWidth(input) {
  measure ??= document.createElement("canvas").getContext("2d");
  measure.font = getComputedStyle(input).font;
  return Math.ceil(measure.measureText(input.value).width);
}

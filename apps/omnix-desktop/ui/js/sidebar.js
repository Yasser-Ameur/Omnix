// The sidebar (Claude, spec section 2): top rows (New session, Open folder,
// Customize opens settings), one project header per distinct `cwd` from
// `GET /sessions` with its session rows underneath (top level sessions only,
// A spawned child shows in the right column's Background tasks panel,
// not here), "Show N more" past eight rows, and a footer strip (avatar,
// "Omnix") that opens the account menu.
//
// The sidebar has no Artifacts or Routines rows, since no server route
// serves either. A project header's search
// and filter icons work: search narrows that project's own rows by
// title, filter narrows them by run state (All, Running, Awaiting).
//
// Rows come from the server's own `GET /events`
// firehose (a `session.list` snapshot on connect, then
// a `session.changed` row on every create, turn start and end, park,
// decision and first user item), read straight, no client side overlay: the
// server's own `awaiting` and `running` fields are the source of truth, and
// the firehose keeps them current without this client polling
// `GET /sessions` after every event of the session on screen. `refresh()`
// (a plain `GET /sessions`) stays only as the boot time paint and the
// fallback `app.js` uses when the stream itself is unavailable.
//
// A tab strip at the top, as the Hermes desktop app stacks its sessions
// pane and a plugin's pane as tabs: SESSIONS, then one tab per plugin that declares a
// `tab` slot. On a plugin's tab its frame stands in for the body (the
// search, the top rows, the projects and the plugin sections, one
// `.sidebar-sessions` panel), the footer staying. The strip is drawn only
// while some plugin has a tab.

import { archivedSessions, sessions as fetchSessions, searchSessions } from "./api.js";
import { branchGlyph, projectCwd } from "./agents.js";
import { failureNote, inlineRename, renameSeed, rowTitle } from "./rename.js";
import { buildMenu, placeMenu, sessionActions } from "./menu.js";
import { railMark } from "./marks.js";
import { mountPluginSlot, setPluginTab } from "./plugins.js";
import { SessionSearch } from "./search.js";
import { isModKey } from "./settings-model.js";
import { isLinkCardOpen } from "./links.js";
import { pinnedFirst, splitArchived, withFlags } from "./sidebar-state.js";

const SHOWN_PER_GROUP = 8;
// The tab the sidebar shows, `sessions` or `plugin:<id>`: a per-viewer
// convenience, so a store that cannot be read or written leaves Sessions.
const TAB_KEY = "omnix:sidebar-tab";
const SESSIONS = "sessions";
const tabKeyOf = (id) => `plugin:${id}`;
const FILTER_LABELS = { all: "All", running: "Running", awaiting: "Awaiting" };

// A row's repository is its worktree's `repo`, else its
// `cwd`; a filter matches when it, trimmed and lower cased, is a substring
// of that, every backslash read as a slash and a trailing slash dropped on
// both sides. The terminal's `/sessions <repo>` runs the same cases
// (`apps/omnix/src/tui/repo_filter_cases.json`).
const normRepo = (p) => String(p).replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();

export function repoMatches(row, filter) {
  const want = normRepo(String(filter ?? "").trim());
  if (!want) return true;
  const repo = row?.worktree?.repo ?? row?.cwd ?? null;
  return repo != null && normRepo(repo).includes(want);
}

// What a repository filter hands `GET /search`: the distinct `cwd`s of the
// matching top level rows (the route compares one cwd exactly, so each is
// asked on its own), `null` when a matching row has none; `project` is the
// one cwd when there is just one; and the matching session ids, so the hits
// can be narrowed here.
export function repoSearchScope(rows, filter) {
  if (!String(filter ?? "").trim()) return { project: null, cwds: null, ids: null };
  const hit = rows.filter((r) => !r.parent && repoMatches(r, filter));
  const cwds = [...new Set(hit.map((r) => r.cwd ?? ""))];
  return {
    project: cwds.length === 1 && cwds[0] ? cwds[0] : null,
    cwds: cwds.length > 0 && cwds.every(Boolean) ? cwds : null,
    ids: new Set(hit.map((r) => r.id)),
  };
}

// The most folders a filtered search asks one at a time; past it (or with a
// matching row that has no folder) the search is the one unscoped request.
const SEARCH_CWD_LIMIT = 5;

export class Sidebar {
  // `onSelect(id)`, `onNewSession(cwd?)`, `onOpenSettings()`,
  // `onOpenAccountMenu(anchorEl)` are all optional callbacks.
  constructor(el, callbacks = {}) {
    this.el = el;
    this.cb = callbacks;
    this.currentId = null;
    this.lastRows = [];
    // The repository filter's text; `repoBox` is one
    // element kept across rebuilds, as the search box is.
    this.repoFilter = "";
    this.repoBox = this.makeRepoBox();
    // Whether a session list has arrived, so the empty state never shows
    // before the first answer.
    this.loaded = false;
    this.expanded = new Set(); // cwd keys with "Show more" already clicked
    this.health = null;
    this.account = null; // `GET /account`, null until it answers
    this.searchQuery = new Map(); // cwd key -> live search text
    this.searchOpen = new Set(); // cwd keys with the search field showing
    this.focusSearch = null; // cwd key whose search field the next render focuses
    this.filterState = new Map(); // cwd key -> "all" | "running" | "awaiting"
    this.openFilterMenu = null;
    this.onOutsideFilterMenu = (e) => {
      if (this.openFilterMenu && !this.openFilterMenu.wrap.contains(e.target)) this.closeFilterMenu();
    };
    // The open row menu (`{id, dropdown}`), the row being
    // renamed (`{id, box}`, `rename.js`'s box), and whether `render` is rebuilding
    // (a blur it causes is not the user leaving the rename box).
    this.rowMenu = null;
    this.renaming = null;
    this.rendering = false;
    this.onOutsideRowMenu = (e) => {
      if (this.rowMenu && !this.rowMenu.dropdown.contains(e.target)) this.closeRowMenu();
    };
    // The search box at the top, one element kept across
    // rebuilds; while it holds a query the hits stand in for the projects.
    this.searchBox = new SessionSearch({
      search: (q) => this.searchScoped(q),
      onOpen: (session, seq) => (this.cb.onOpenHit ?? (() => {}))(session, seq),
      onActive: (active) => this.el.classList.toggle("searching", active),
    });
    // Ctrl+F while the sidebar has focus is the sidebar's on every tab, and
    // goes to the search box, which only the Sessions tab shows.
    this.el.addEventListener("keydown", (e) => {
      if ((e.ctrlKey || e.metaKey) && !e.altKey && e.key.toLowerCase() === "f") {
        e.preventDefault();
        if (this.shownTab === SESSIONS) this.searchBox.focus();
      }
    });
    // The tab strip, kept across rebuilds; `tabChoice` is
    // the tab chosen last, `shownTab` the one shown (Sessions while the
    // chosen plugin is not live).
    this.tabChoice = readTab();
    this.shownTab = SESSIONS;
    this.visibleTab = null;
    // The Sessions body, one panel the strip's Sessions tab controls.
    this.sessionsEl = document.createElement("div");
    this.sessionsEl.className = "sidebar-sessions";
    this.sessionsEl.id = "sidebar-sessions";
    this.tabStrip = document.createElement("div");
    this.tabStrip.className = "sidebar-tabs";
    this.tabStrip.setAttribute("role", "tablist");
    this.tabStrip.setAttribute("aria-label", "Sidebar");
    this.tabStrip.hidden = true;
    this.tabStrip.addEventListener("keydown", (e) => this.onTabKey(e));
    // Ctrl+1 to Ctrl+9 pick the Nth tab from anywhere but a terminal,
    // which keeps its keys (app.js's own table takes no digit), and never
    // while Settings or a link's card owns the keyboard, as app.js's keys.
    document.addEventListener?.("keydown", (e) => {
      const n = /^Digit([1-9])$/.exec(e.code ?? "")?.[1];
      if (!n || !isModKey(e) || e.altKey || e.shiftKey || e.defaultPrevented || this.tabStrip.hidden) return;
      if (document.activeElement?.closest?.(".term-screen")) return;
      if (document.getElementById?.("settings-page")?.hidden === false || isLinkCardOpen()) return;
      const tab = this.tabStrip.children[Number(n) - 1];
      if (!tab) return;
      e.preventDefault();
      this.chooseTab(tab.dataset.tab);
    });
    // Whether the Archived section at the foot is open.
    this.archivedOpen = false;
    this.render();
    // A collapsed sidebar (the phone's overlay closed too), or one the
    // layout hides (under 800 px with the right column open, base.css),
    // shows no tab, so a plugin's frame hears it is hidden: `#shell`'s class
    // and the sidebar's own box say which.
    const shell = this.el.parentNode;
    if (shell && typeof MutationObserver === "function") {
      new MutationObserver(() => this.showTab()).observe(shell, { attributes: true, attributeFilter: ["class"] });
    }
    if (typeof ResizeObserver === "function") new ResizeObserver(() => this.showTab()).observe(this.el);
  }

  // The filter box at the top of the list.
  makeRepoBox() {
    const wrap = document.createElement("div");
    wrap.className = "sidebar-repo-filter";
    const input = document.createElement("input");
    input.type = "search";
    input.className = "sidebar-search-input sidebar-repo-input";
    input.placeholder = "Filter by repository";
    input.setAttribute("aria-label", "Filter sessions by repository");
    input.addEventListener("input", () => {
      this.repoFilter = input.value.trim();
      this.render();
    });
    wrap.appendChild(input);
    this.repoInput = input;
    return wrap;
  }

  // The rows a repository filter leaves: a child agent follows its root
  // session's match (a child whose parent is not in the list is its own).
  filteredRows() {
    const filter = this.repoFilter;
    if (!filter) return this.lastRows;
    const byId = new Map(this.lastRows.map((r) => [r.id, r]));
    const rootOf = (row) => {
      let at = row;
      for (let hops = 0; at.parent && byId.has(at.parent) && hops < 64; hops += 1) at = byId.get(at.parent);
      return at;
    };
    return this.lastRows.filter((r) => repoMatches(rootOf(r), filter));
  }

  // `GET /search`, narrowed by the filter. The route's `project` compares
  // one folder exactly, so with up to five matching folders each is asked
  // on its own (50 hits each) and the answers are merged newest first (the
  // route's second ranking key; it sends no hit count) and cut to 50, so
  // other repositories' hits never use the budget up. With more folders, or
  // a matching session that has none, the search is unscoped: the most it
  // answers (200) is asked, cut to the matching sessions and to 50, which
  // can miss a match that ranks past the 200th hit of every session.
  async searchScoped(q) {
    const scope = repoSearchScope(this.lastRows, this.repoFilter);
    const ask = this.cb.onSearch ?? searchSessions;
    if (!scope.ids) return ask(q, 50);
    const narrow = (hits) => hits.filter((h) => scope.ids.has(h.session));
    if (scope.cwds && scope.cwds.length <= SEARCH_CWD_LIMIT) {
      // One folder failing leaves the others' hits: the failed folders ride
      // on the answer for the search box to name; all failing is the
      // search failing.
      const settled = await Promise.allSettled(scope.cwds.map((cwd) => ask(q, 50, cwd)));
      const failed = scope.cwds.filter((_, i) => settled[i].status === "rejected");
      if (failed.length === settled.length) throw settled[0].reason;
      const answers = settled.filter((r) => r.status === "fulfilled").map((r) => r.value);
      const hits = answers
        .flatMap((a) => (Array.isArray(a?.hits) ? a.hits : []))
        .sort((a, b) => (b.at ?? 0) - (a.at ?? 0));
      const oldest = Object.assign({}, ...answers.map((a) => a?.oldest_indexed ?? {}));
      return { hits: narrow(hits).slice(0, 50), oldest_indexed: oldest, failed };
    }
    const answer = await ask(q, 200);
    if (!Array.isArray(answer?.hits)) return answer;
    return { ...answer, hits: narrow(answer.hits).slice(0, 50) };
  }

  // `/search <words>` from the composer: the words in the
  // box, asked, and the box focused, on the Sessions tab.
  search(words) {
    this.chooseTab(SESSIONS);
    this.searchBox.input.value = words;
    this.searchBox.changed();
    this.searchBox.focus();
  }

  closeFilterMenu({ restoreFocus = false } = {}) {
    if (!this.openFilterMenu) return;
    const { key, dropdown } = this.openFilterMenu;
    dropdown.remove();
    this.openFilterMenu = null;
    document.removeEventListener("mousedown", this.onOutsideFilterMenu);
    if (restoreFocus) this.filterButton(key)?.focus();
  }

  async refresh() {
    // The default list leaves the archived rows out; the Archived section
    // reads them apart.
    const [live, archived] = await Promise.all([fetchSessions(), archivedSessions().catch(() => [])]);
    const rows = [...live, ...(Array.isArray(archived) ? archived : [])];
    this.lastRows = rows;
    this.loaded = true;
    this.render();
    return rows;
  }

  // A `session.list` snapshot (the firehose's own first event): replaces the
  // whole row set. app.js drops a row the snapshot does not hold first,
  // through `removeRow`, so an open delete dialog on it has closed already.
  setRows(rows) {
    this.replaceRows(rows, rows);
    this.deleteDialog?.refresh();
  }

  // A `session.changed` row (the firehose's per-update event): merges into
  // the existing set by id, adding a not-yet-seen session (a fresh
  // `POST /sessions` this client did not itself create, or one from another
  // client) rather than dropping it.
  upsertRow(row) {
    const index = this.lastRows.findIndex((r) => r.id === row.id);
    if (index === -1) this.replaceRows([...this.lastRows, row], [row]);
    else this.replaceRows(this.lastRows.map((r) => (r.id === row.id ? row : r)), [row]);
    this.deleteDialog?.refresh();
  }

  // Takes a new row set. When the list would show the same rows in the same
  // order (a turn starting or ending, a title landing), only the `changed`
  // rows already drawn are repainted where they stand, so the row under the
  // pointer keeps its :hover, its hover button and any click in flight, as
  // Claude's and Codex's own lists do; anything else rebuilds the list.
  replaceRows(rows, changed) {
    const before = this.layoutKey();
    const first = !this.loaded;
    this.lastRows = rows;
    this.loaded = true;
    if (first || this.layoutKey() !== before) {
      this.render();
      return;
    }
    for (const row of changed) {
      const button = this.el.querySelector(`.session-row[data-id="${CSS.escape(row.id)}"]`);
      if (button) paintRow(button, row);
    }
  }

  // What the list draws, row by row: each project group, the rows it shows
  // in order and how many "Show N more" hides.
  // Ids and counts joined, no row stringified.
  layoutKey() {
    let out = "";
    for (const group of groupByCwd(this.filteredRows())) {
      const key = group.cwd ?? "";
      const shown = this.shownRows(group, key);
      out += `${key}\u0001${shown.length}\u0001${shown.map((r) => r.id).join("\u0002")}\u0001${this.remaining(group, key)}\u0003`;
    }
    // The Archived section: its rows, and whether it is open.
    const { archived } = splitArchived(this.filteredRows().filter((r) => !r.parent));
    out += `${this.archivedOpen}\u0001${archived.map((r) => r.id).join("\u0002")}`;
    return out;
  }

  shownRows(group, key) {
    const topLevel = group.rows.filter((r) => !r.parent);
    const filtered = filterRows(topLevel, this.searchQuery.get(key), this.filterState.get(key) ?? "all");
    return this.expanded.has(key) ? filtered : filtered.slice(0, SHOWN_PER_GROUP);
  }

  remaining(group, key) {
    return remainingCount(group, key, this.expanded, this.searchQuery, this.filterState);
  }

  // Kept for the account menu's Version row (`getVersion` in app.js); the
  // sidebar itself draws nothing from it, so no re-render.
  setHealth(health) {
    this.health = health;
  }

  // Asked again on every window focus, so an unchanged account draws
  // nothing and a changed one replaces only the footer, never the list.
  setAccount(account) {
    if (JSON.stringify(account) === JSON.stringify(this.account)) return;
    this.account = account;
    const footer = this.renderFooter();
    if (this.footerEl?.parentNode === this.el) this.footerEl.replaceWith(footer);
    this.footerEl = footer;
    if (!footer.parentNode) this.render();
  }

  // A selection moves `aria-current`, never
  // rebuilds the list.
  select(id) {
    this.currentId = id;
    for (const row of this.el.querySelectorAll('.session-row[aria-current="true"]')) {
      row.setAttribute("aria-current", "false");
    }
    if (id != null) {
      this.el.querySelector(`.session-row[data-id="${CSS.escape(id)}"]`)?.setAttribute("aria-current", "true");
    }
  }

  render() {
    const input = this.renaming?.box.input;
    const hadFocus = !!input && document.activeElement === input;
    const caret = hadFocus ? [input.selectionStart, input.selectionEnd, input.scrollLeft] : null;
    const menuFocus = this.rowMenu?.dropdown.contains(document.activeElement) ? document.activeElement : null;
    // The filter menu and its button come through a rebuild the same way.
    const filterMenuFocus = this.openFilterMenu?.dropdown.contains(document.activeElement)
      ? document.activeElement
      : null;
    const filterFocus = this.el.contains(document.activeElement)
      ? document.activeElement.dataset?.filterKey
      : undefined;
    // A focused row is replaced by the rebuild (a firehose row, a rename's
    // own `session.changed`); its twin takes the focus back, so a keyboard
    // user keeps their place in the list.
    const focusedRow = this.el.contains(document.activeElement)
      ? document.activeElement.closest(".session-row")?.dataset.id
      : null;
    // A search field keeps the focus and caret it had; the render that
    // opens one focuses it once (`focusSearch`), and no other render takes
    // the focus from wherever it is (a rename box, a row).
    const field = document.activeElement?.closest?.(".project-search-input");
    const search = field && this.el.contains(field)
      ? { key: field.dataset.key, start: field.selectionStart, end: field.selectionEnd }
      : null;
    this.rendering = true;
    // Plugin sections, one element kept across rebuilds and never
    // detached by one, since a plugin's section is
    // a frame, and a frame taken out of the page and put back reloads.
    const slot = (this.pluginSlotEl ??= mountPluginSlot("sidebar", document.createElement("div")));
    // The plugins' tabs, kept the same way; each redraw of
    // the mount draws the strip again, so the element is kept before the
    // mount's first redraw.
    if (!this.tabSlotEl) {
      this.tabSlotEl = document.createElement("div");
      mountPluginSlot("tab", this.tabSlotEl, undefined, () => this.drawTabs());
    }
    const tabs = this.tabSlotEl;
    const panel = this.sessionsEl;
    const searchEl = this.searchBox.el;
    const kept = [this.tabStrip, panel, tabs];
    for (const child of [...this.el.childNodes]) if (!kept.includes(child)) child.remove();
    if (this.tabStrip.parentNode !== this.el) this.el.insertBefore(this.tabStrip, this.el.firstChild);
    if (panel.parentNode !== this.el) this.el.insertBefore(panel, this.tabStrip.nextSibling ?? null);
    if (tabs.parentNode !== this.el) this.el.insertBefore(tabs, panel.nextSibling ?? null);
    const repoEl = this.repoBox;
    for (const child of [...panel.childNodes]) if (child !== slot && child !== searchEl && child !== repoEl) child.remove();
    if (searchEl.parentNode !== panel) panel.insertBefore(searchEl, panel.firstChild);
    if (repoEl.parentNode !== panel) panel.insertBefore(repoEl, searchEl.nextSibling);
    if (slot.parentNode !== panel) panel.appendChild(slot);
    panel.insertBefore(this.renderTopRows(), slot);
    panel.insertBefore(this.renderProjects(), slot);
    // The footer is the account's alone (`setAccount`): a list rebuild
    // moves it, never builds it again.
    this.el.appendChild((this.footerEl ??= this.renderFooter()));
    this.showTab();
    this.rendering = false;
    // A row no longer drawn (deleted, filtered, past "Show more") lets its
    // node go.
    for (const [id, kept] of this.rowEls ?? []) if (!kept.li.isConnected) this.rowEls.delete(id);
    // A firehose row can land while the row menu is open: the menu stays
    // where it is, over the rebuilt list, unless its own row is gone.
    if (this.rowMenu) {
      if (this.lastRows.some((r) => r.id === this.rowMenu.id)) {
        this.el.appendChild(this.rowMenu.dropdown);
        menuFocus?.focus();
      } else {
        this.closeRowMenu();
      }
    }
    if (this.openFilterMenu) {
      const button = this.filterButton(this.openFilterMenu.key);
      if (button) {
        this.openFilterMenu.button = button;
        this.el.appendChild(this.openFilterMenu.dropdown);
        filterMenuFocus?.focus();
      } else {
        this.closeFilterMenu();
      }
    }
    if (filterFocus !== undefined) this.filterButton(filterFocus)?.focus();
    if (focusedRow && !hadFocus && !menuFocus) {
      this.el.querySelector(`.session-row[data-id="${CSS.escape(focusedRow)}"]`)?.focus();
    }
    if (hadFocus && input.isConnected) {
      input.focus();
      input.setSelectionRange(caret[0], caret[1]);
      input.scrollLeft = caret[2];
    }
    const searchKey = this.focusSearch ?? search?.key;
    this.focusSearch = null;
    if (searchKey != null) {
      const twin = [...this.el.querySelectorAll(".project-search-input")].find(
        (i) => i.dataset.key === searchKey,
      );
      twin?.focus();
      if (twin && search?.key === searchKey) twin.setSelectionRange(search.start, search.end);
    }
  }

  // The strip's tabs, Sessions then each plugin's in the
  // `tab` mount's order, built again only when they change, so a focused
  // tab keeps focus across a plugin redraw.
  drawTabs() {
    const want = [{ id: SESSIONS, dom: "sidebar-tab-sessions", title: "Sessions", controls: "sidebar-sessions" }];
    for (const node of this.tabSlotEl?.children ?? []) {
      const { plugin } = node.dataset;
      const dom = `sidebar-tab-plugin-${plugin}`;
      want.push({ id: tabKeyOf(plugin), dom, title: node.dataset.tabTitle || plugin, controls: node.id });
      node.setAttribute("role", "tabpanel");
      node.setAttribute("aria-labelledby", dom);
    }
    const key = JSON.stringify(want);
    if (key !== this.tabKey) {
      this.tabKey = key;
      const focused = this.tabStrip.contains(document.activeElement) ? document.activeElement.dataset?.tab : null;
      this.tabStrip.replaceChildren(...want.map(({ id, dom, title, controls }) => {
        const tab = document.createElement("button");
        tab.type = "button";
        tab.className = "sidebar-tab";
        tab.id = dom;
        tab.title = title;
        tab.dataset.tab = id;
        tab.setAttribute("role", "tab");
        tab.setAttribute("aria-controls", controls);
        tab.textContent = title;
        tab.addEventListener("click", () => this.chooseTab(id));
        return tab;
      }));
      if (focused) [...this.tabStrip.children].find((t) => t.dataset.tab === focused)?.focus();
    }
    this.showTab();
  }

  // A tab picked by a click, a key or `/search`: kept for the next start.
  chooseTab(id) {
    this.tabChoice = id;
    try {
      globalThis.localStorage?.setItem(TAB_KEY, id);
    } catch {
      // A store that refuses keeps the choice for this window alone.
    }
    this.showTab();
  }

  // Draws the chosen tab, or Sessions while its plugin is not live: the
  // strip's selection, which panel shows, the focus a hidden part held, and
  // the host told which tab frame is on screen (none while collapsed).
  showTab() {
    const tabs = [...this.tabStrip.children];
    const shown = tabs.some((t) => t.dataset.tab === this.tabChoice) ? this.tabChoice : SESSIONS;
    this.tabStrip.hidden = tabs.length < 2;
    let selected = null;
    for (const tab of tabs) {
      const on = tab.dataset.tab === shown;
      if (on) selected = tab;
      tab.setAttribute("aria-selected", String(on));
      tab.setAttribute("tabindex", on ? "0" : "-1");
    }
    const onPlugin = shown !== SESSIONS;
    this.sessionsEl.hidden = onPlugin;
    if (this.tabStrip.hidden) {
      this.sessionsEl.removeAttribute("role");
      this.sessionsEl.removeAttribute("aria-labelledby");
    } else {
      this.sessionsEl.setAttribute("role", "tabpanel");
      this.sessionsEl.setAttribute("aria-labelledby", "sidebar-tab-sessions");
    }
    if (this.tabSlotEl) {
      this.tabSlotEl.hidden = !onPlugin;
      for (const node of this.tabSlotEl.children) node.hidden = tabKeyOf(node.dataset.plugin) !== shown;
    }
    this.shownTab = shown;
    // A focused part the choice hid hands focus to the chosen tab, never
    // to the page.
    if (selected && !this.tabStrip.hidden && this.hides(document.activeElement)) selected.focus();
    const visible = onPlugin && !this.collapsed() ? shown.slice("plugin:".length) : null;
    if (visible === this.visibleTab) return;
    this.visibleTab = visible;
    setPluginTab(visible);
  }

  // Whether `node` sits in a part of the sidebar a tab hid.
  hides(node) {
    for (let n = node; n && n !== this.el; n = n.parentNode) if (n.hidden) return true;
    return false;
  }

  // Whether the sidebar is off screen: collapsed (`#shell.sidebar-collapsed`,
  // the phone's overlay closed included) or drawn with no box at all.
  collapsed() {
    for (let n = this.el.parentNode; n; n = n.parentNode) if (n.classList?.contains("sidebar-collapsed")) return true;
    return this.el.getClientRects?.().length === 0;
  }

  // Left and Right move along the strip and choose (wrapping), Home and
  // End go to its ends, as a tablist's keys do.
  onTabKey(e) {
    const tabs = [...this.tabStrip.children];
    const at = tabs.indexOf(e.target?.closest?.(".sidebar-tab") ?? e.target);
    const to = { ArrowLeft: at - 1, ArrowRight: at + 1, Home: 0, End: tabs.length - 1 }[e.key];
    if (at < 0 || to === undefined) return;
    e.preventDefault();
    const next = tabs[(to + tabs.length) % tabs.length];
    this.chooseTab(next.dataset.tab);
    next.focus();
  }

  // "Artifacts" and "Routines" named no server route to wire, so they
  // are dropped rather than shown as dead disabled buttons.
  renderTopRows() {
    const ul = document.createElement("ul");
    ul.className = "sidebar-top";
    ul.append(
      topRow("plus", "New session", { onClick: () => (this.cb.onNewSession ?? (() => {}))() }),
      // The same picker File > Open folder
      // opens, at the top of the sidebar rather than behind a menu; the
      // chosen cwd creates a session and its project group appears,
      // selected.
      topRow("folder", "Open folder", { onClick: () => (this.cb.onOpenFolder ?? (() => {}))() }),
      topRow("sliders", "Customize", { onClick: () => (this.cb.onOpenSettings ?? (() => {}))() }),
    );
    return ul;
  }

  renderProjects() {
    const wrap = document.createElement("div");
    wrap.className = "sidebar-projects";
    wrap.id = "sidebar-projects";
    const groups = groupByCwd(this.filteredRows());
    // The sessions list's empty state carries the rail mark (DESIGN.md
    // "Motif and mark").
    if (this.loaded && groups.length === 0) {
      const empty = document.createElement("div");
      empty.className = "sessions-empty";
      const words = document.createElement("span");
      words.textContent = this.repoFilter ? "No session in that repository" : "No sessions yet";
      empty.append(railMark(16), words);
      wrap.appendChild(empty);
    }
    let anyCollapsed = false;
    for (const group of groups) {
      wrap.appendChild(this.renderGroup(group));
      const key = group.cwd ?? "";
      if (remainingCount(group, key, this.expanded, this.searchQuery, this.filterState) > 0) {
        anyCollapsed = true;
      }
    }
    // "Load more sessions" (below every project's own "Show N
    // more"): expands every group at once. There is no pagination route on
    // `GET /sessions` (docs/omnix.md 4.10), so
    // this reveals the rows this client already has rather than fetching
    // more from the server.
    if (anyCollapsed) {
      const loadMore = document.createElement("button");
      loadMore.type = "button";
      loadMore.className = "load-more-sessions";
      loadMore.textContent = "Load more sessions";
      loadMore.addEventListener("click", () => {
        for (const group of groups) this.expanded.add(group.cwd ?? "");
        this.render();
      });
      wrap.appendChild(loadMore);
    }
    const archived = this.renderArchived();
    if (archived) wrap.appendChild(archived);
    return wrap;
  }

  // The archived rows, out of their projects, in one
  // section folded at the list's foot, newest first; a click opens it.
  renderArchived() {
    const { archived } = splitArchived(this.filteredRows().filter((r) => !r.parent));
    if (archived.length === 0) return null;
    const section = document.createElement("div");
    section.className = "archived-section";
    const toggle = document.createElement("button");
    toggle.type = "button";
    toggle.className = "archived-toggle";
    toggle.setAttribute("aria-expanded", String(this.archivedOpen));
    const chevron = svgIcon("chevron");
    chevron.classList.add("archived-chevron");
    const label = document.createElement("span");
    label.textContent = `Archived (${archived.length})`;
    toggle.append(chevron, label);
    toggle.addEventListener("click", () => {
      this.archivedOpen = !this.archivedOpen;
      this.render();
      this.el.querySelector(".archived-toggle")?.focus();
    });
    section.appendChild(toggle);
    if (this.archivedOpen) {
      const ul = document.createElement("ul");
      ul.className = "session-rows archived-rows";
      ul.setAttribute("aria-label", "Archived sessions");
      for (const row of [...archived].reverse()) ul.appendChild(this.renderSessionRow(row));
      section.appendChild(ul);
    }
    return section;
  }

  renderGroup(group) {
    const key = group.cwd ?? "";
    const wrap = document.createElement("div");
    wrap.className = "project-group";
    const header = document.createElement("div");
    header.className = "project-header";
    const name = document.createElement("span");
    name.className = "project-name";
    name.appendChild(svgIcon("folder"));
    const label = document.createElement("span");
    label.textContent = group.name;
    // The group already shows only the
    // folder's own name, never the absolute cwd; the absolute still sits in
    // a title attribute for a hover, the same rule every other row follows.
    if (group.cwd) name.title = group.cwd;
    name.appendChild(label);
    const actions = document.createElement("span");
    actions.className = "project-actions";
    const addBtn = iconButton("plus-small", `New session in ${group.name}`);
    addBtn.addEventListener("click", () => (this.cb.onNewSession ?? (() => {}))(group.cwd));
    const searchBtn = iconButton("search", `Search ${group.name}`);
    searchBtn.classList.toggle("active", this.searchOpen.has(key));
    searchBtn.addEventListener("click", () => {
      if (this.searchOpen.has(key)) {
        this.searchOpen.delete(key);
        this.searchQuery.delete(key);
      } else {
        this.searchOpen.add(key);
        this.focusSearch = key;
      }
      this.render();
    });
    const filterState = this.filterState.get(key) ?? "all";
    const filterBtn = iconButton("filter", `Filter ${group.name} (${FILTER_LABELS[filterState]})`);
    filterBtn.classList.toggle("active", filterState !== "all");
    filterBtn.dataset.filterKey = key;
    filterBtn.addEventListener("click", () => this.toggleFilterMenu(filterBtn, key, group.name));
    actions.append(addBtn, searchBtn, filterBtn);
    header.append(name, actions);
    wrap.appendChild(header);

    if (this.searchOpen.has(key)) {
      const searchRow = document.createElement("div");
      searchRow.className = "project-search-row";
      const input = document.createElement("input");
      input.type = "text";
      input.className = "project-search-input";
      input.placeholder = `Search ${group.name}`;
      input.value = this.searchQuery.get(key) ?? "";
      input.dataset.key = key;
      input.setAttribute("aria-label", `Search sessions in ${group.name}`);
      input.addEventListener("input", () => {
        this.searchQuery.set(key, input.value);
        this.renderSessionListInto(ul, group, key);
        const rem = remainingCount(group, key, this.expanded, this.searchQuery, this.filterState);
        moreBtnEl.hidden = rem <= 0;
        if (rem > 0) moreBtnEl.textContent = `Show ${rem} more`;
      });
      searchRow.appendChild(input);
      wrap.appendChild(searchRow);
    }

    // Only top level sessions show here; a spawned child belongs to
    // the right column's Background tasks panel instead.
    const ul = document.createElement("ul");
    ul.className = "session-rows";
    wrap.appendChild(ul);
    this.renderSessionListInto(ul, group, key);

    const moreBtnEl = document.createElement("button");
    moreBtnEl.type = "button";
    moreBtnEl.className = "show-more";
    moreBtnEl.addEventListener("click", () => {
      this.expanded.add(key);
      this.render();
    });
    const initialRemaining = remainingCount(group, key, this.expanded, this.searchQuery, this.filterState);
    moreBtnEl.hidden = initialRemaining <= 0;
    moreBtnEl.textContent = `Show ${initialRemaining} more`;
    wrap.appendChild(moreBtnEl);
    return wrap;
  }

  // Filters, orders and paints one group's rows into an already mounted
  // `<ul>`, shared by the initial render and the search field's live input
  // handler so typing never rebuilds the whole sidebar (which would drop
  // focus out of the field on every keystroke).
  renderSessionListInto(ul, group, key) {
    ul.innerHTML = "";
    const shown = this.shownRows(group, key);
    for (const row of shown) ul.appendChild(this.renderSessionRow(row));
    if (shown.length === 0) {
      const empty = document.createElement("li");
      empty.className = "session-empty";
      empty.textContent = "No matching sessions";
      ul.appendChild(empty);
    }
  }

  // Built on `menu.js` like the row menu beside it: arrow keys, Escape and
  // Tab, and focus back to the filter button once it closes.
  toggleFilterMenu(button, key, name) {
    if (this.openFilterMenu?.button === button) {
      this.closeFilterMenu();
      return;
    }
    this.closeFilterMenu();
    this.closeRowMenu();
    const current = this.filterState.get(key) ?? "all";
    const items = ["all", "running", "awaiting"].map((value) => ({
      label: value === current ? `✓ ${FILTER_LABELS[value]}` : FILTER_LABELS[value],
      run: () => {
        if (value === "all") this.filterState.delete(key);
        else this.filterState.set(key, value);
        this.render();
        this.filterButton(key)?.focus();
      },
    }));
    const dropdown = buildMenu(items, {
      label: `Filter ${name}`,
      close: (restoreFocus) => this.closeFilterMenu({ restoreFocus }),
    });
    dropdown.style.position = "fixed";
    this.el.appendChild(dropdown);
    this.openFilterMenu = { wrap: this.el, button, dropdown, key };
    placeMenu(dropdown, { button });
    setTimeout(() => document.addEventListener("mousedown", this.onOutsideFilterMenu), 0);
  }

  filterButton(key) {
    return this.el.querySelector(`[data-filter-key="${CSS.escape(key)}"]`);
  }

  // A row drawn before is the same node, moved
  // and repainted, never built again; a row being renamed is built fresh
  // around its box. Its handlers read only `row.id` (the menu reads the
  // row as it is now).
  renderSessionRow(row) {
    const renaming = this.renaming?.id === row.id;
    const rowEls = (this.rowEls ??= new Map());
    const kept = renaming ? null : rowEls.get(row.id);
    if (kept && kept.parent === (row.parent ?? null)) {
      const { li, button } = kept;
      li.classList.toggle("menu-target", this.rowMenu?.id === row.id || this.deleteDialog?.id === row.id);
      li.classList.toggle("menu-at-pointer", this.rowMenu?.id === row.id && !!this.rowMenu.atPointer);
      button.setAttribute("aria-current", String(row.id === this.currentId));
      li.querySelector(".session-kebab")?.setAttribute("aria-expanded", String(this.rowMenu?.id === row.id));
      paintRow(button, row);
      return li;
    }
    const li = this.buildSessionRow(row, renaming);
    if (renaming) rowEls.delete(row.id);
    else rowEls.set(row.id, { li, button: li.firstChild, parent: row.parent ?? null });
    return li;
  }

  buildSessionRow(row, renaming) {
    const li = document.createElement("li");
    li.className = "session-item";
    // The row a menu or the delete dialog is about keeps its hover ground.
    if (this.rowMenu?.id === row.id || this.deleteDialog?.id === row.id) {
      li.classList.add("menu-target");
    }
    if (this.rowMenu?.id === row.id && this.rowMenu.atPointer) li.classList.add("menu-at-pointer");
    // While renaming, the row is a plain box around the text field: an
    // input nested in a button is invalid and reads as the button's name.
    const button = document.createElement(renaming ? "div" : "button");
    // A spawned child (docs/omnix.md 4.16) sits indented under its parent.
    button.className = row.parent ? "session-row child" : "session-row";
    button.dataset.id = row.id;
    if (row.parent) button.dataset.parent = row.parent;
    button.setAttribute("aria-current", String(row.id === this.currentId));

    const glyph = document.createElement("span");
    glyph.className = "state-glyph";
    const title = document.createElement("span");
    title.className = "title";
    // The unread dot before the title, the pin after it.
    const dot = document.createElement("span");
    dot.className = "unread-dot";
    dot.setAttribute("role", "img");
    dot.setAttribute("aria-label", "Unread");
    const pin = document.createElement("span");
    pin.className = "pin-glyph";
    pin.setAttribute("role", "img");
    pin.setAttribute("aria-label", "Pinned");
    pin.appendChild(svgIcon("pin"));
    button.append(glyph, dot, title, pin);
    paintRow(button, row);
    li.appendChild(button);

    if (renaming) {
      // The one box survives every re-render (a firehose row can land
      // mid-edit), so the text and the caret stay where the user left them.
      li.classList.add("renaming");
      title.replaceWith(this.renaming.box.el);
    } else {
      button.addEventListener("click", () => (this.cb.onSelect ?? (() => {}))(row.id));
      // A right click opens the row's own menu at the
      // pointer, Shift+F10 or the menu key under the row, and the hover
      // button below under itself. The hover button stays out of the tab
      // order, as a native list's row menu does.
      button.addEventListener("contextmenu", (e) => {
        e.preventDefault();
        if (e.button === 2) this.openRowMenu(row, { x: e.clientX, y: e.clientY });
        else this.openRowMenu(row, { under: button });
      });
      button.addEventListener("keydown", (e) => {
        if (e.key === "F10" && e.shiftKey) {
          e.preventDefault();
          this.openRowMenu(row, { under: button });
        } else if (e.key === "F2") {
          // Claude desktop's and VS Code's own rename key.
          e.preventDefault();
          this.startRename(row.id);
        }
      });
      const kebab = iconButton("more", "Session actions");
      kebab.tabIndex = -1;
      kebab.classList.add("session-kebab");
      kebab.setAttribute("aria-haspopup", "menu");
      kebab.setAttribute("aria-expanded", String(this.rowMenu?.id === row.id));
      kebab.addEventListener("click", (e) => {
        e.stopPropagation();
        if (this.rowMenu?.id === row.id) this.closeRowMenu();
        else this.openRowMenu(row, { button: kebab });
      });
      li.appendChild(kebab);
    }
    return li;
  }

  // --- The row menu, inline rename and the delete dialog ---

  /// Mirrors `Header.closeIfOpen` for app.js's one ordered Escape handler.
  closeIfOpen() {
    if (!this.rowMenu) return false;
    this.closeRowMenu();
    return true;
  }

  closeRowMenu({ restoreFocus = false } = {}) {
    if (!this.rowMenu) return;
    const { id, dropdown } = this.rowMenu;
    dropdown.remove();
    this.rowMenu = null;
    document.removeEventListener("mousedown", this.onOutsideRowMenu);
    this.el.querySelectorAll(".session-kebab[aria-expanded='true']").forEach((k) =>
      k.setAttribute("aria-expanded", "false"),
    );
    this.el.querySelectorAll(".session-item.menu-target").forEach((li) =>
      li.classList.remove("menu-target", "menu-at-pointer"),
    );
    if (restoreFocus) {
      this.el.querySelector(`.session-row[data-id="${CSS.escape(id)}"]`)?.focus();
    }
  }

  // `at` is `{x, y}` for a right click, `{button}` for the hover button or
  // `{under}` (the row) for the keyboard.
  openRowMenu(row, at) {
    // A repainted row keeps the handlers it was built with: read it as it is now.
    row = this.lastRows.find((r) => r.id === row.id) ?? row;
    this.closeRowMenu();
    this.closeFilterMenu();
    const dropdown = buildMenu(
      withFlags(
        sessionActions(row.id, !!row.running, {
          rename: () => this.startRename(row.id),
          fork: () => (this.cb.onFork ?? (() => {}))(row.id),
          remove: () => this.confirmDelete(row),
        }),
        row,
        { setFlag: this.cb.onSetFlag, usage: this.cb.onUsage },
      ),
      {
        label: `Actions for ${rowTitle(row)}`,
        close: (restoreFocus) => this.closeRowMenu({ restoreFocus }),
      },
    );
    dropdown.style.position = "fixed";
    this.el.appendChild(dropdown);
    // A menu opened at the pointer would cover most of the row's hover
    // button, leaving an empty stub of it above the menu: the button hides.
    const atPointer = "x" in at;
    this.rowMenu = { id: row.id, dropdown, atPointer };
    const li = this.el.querySelector(`li:has(> .session-row[data-id="${CSS.escape(row.id)}"])`);
    li?.classList.add("menu-target");
    if (atPointer) li?.classList.add("menu-at-pointer");
    li?.querySelector(".session-kebab")?.setAttribute("aria-expanded", "true");
    placeMenu(dropdown, at);
    setTimeout(() => {
      if (this.rowMenu?.dropdown === dropdown) {
        document.addEventListener("mousedown", this.onOutsideRowMenu);
      }
    }, 0);
  }

  /// Swaps a row's title for `rename.js`'s box: Enter saves, Escape
  /// cancels, leaving it saves a changed title the way a file rename does,
  /// and a refusal keeps it open with the reason.
  startRename(id) {
    const row = this.lastRows.find((r) => r.id === id);
    if (!row) return;
    const box = inlineRename({
      // Seeded with the label the row shows (`renameSeed`), so the box
      // replaces it word for word; saving it unchanged sends nothing.
      original: renameSeed(row),
      className: "session-rename-input",
      ignoreBlur: () => this.rendering,
      // `onRename` shows the new title at once and puts the previous one back
      // itself when the server refuses it.
      onSave: (title) => (this.cb.onRename ?? (async () => {}))(id, title),
      // The row's note stays over the sidebar.
      noteFitsBox: true,
      onClose: () => {
        if (this.renaming?.box !== box) return;
        this.renaming = null;
        this.render();
        this.el.querySelector(`.session-row[data-id="${CSS.escape(id)}"]`)?.focus();
      },
    });
    this.renaming = { id, box };
    this.render();
    box.open();
  }

  // A title this client already knows (its own rename's answer, before the
  // firehose row lands), kept in `lastRows` so a re-render shows it.
  setTitle(id, title) {
    const row = this.lastRows.find((r) => r.id === id);
    if (!row) return;
    const fresh = { ...row, title };
    this.replaceRows(this.lastRows.map((r) => (r.id === id ? fresh : r)), [fresh]);
  }

  /// Asks before deleting, in a small dialog that names the session, says
  /// when a running turn will be stopped and how many agent sessions go
  /// with it. A turn running or waiting on a decision (the server refuses a
  /// plain delete for both) makes the button "Stop and delete"; a 409 (a
  /// turn started meanwhile) does the same and says why. An undo's 409
  /// says to wait for it and leaves the button, and a 409 on a forced
  /// delete says the stop failed.
  confirmDelete(row) {
    // The menu item that opened this is already gone, so focus goes back to
    // whatever held it before, else to the row itself.
    const opener = document.activeElement === document.body ? null : document.activeElement;
    // A 409 on a plain delete forces every later try, whatever the rows say.
    let forced = false;
    let force = false;
    const scrim = document.createElement("div");
    scrim.className = "dialog-scrim";
    const dialog = document.createElement("div");
    dialog.className = "confirm-dialog";
    dialog.setAttribute("role", "alertdialog");
    dialog.setAttribute("aria-modal", "true");
    dialog.setAttribute("aria-labelledby", "confirm-dialog-title");
    dialog.setAttribute("aria-describedby", "confirm-dialog-body");

    const heading = document.createElement("h2");
    heading.id = "confirm-dialog-title";
    heading.className = "confirm-dialog-title";
    heading.textContent = "Delete session?";

    // The title sits in quotes: one taken from a first message usually
    // ends in its own full stop or an ellipsis.
    const body = document.createElement("p");
    body.id = "confirm-dialog-body";
    body.className = "confirm-dialog-body";
    // A 409's note is information (the button already says what happens);
    // a failure is the danger line.
    const error = document.createElement("p");
    error.className = "confirm-dialog-error";
    error.setAttribute("role", "status");
    error.hidden = true;
    const stopLabel = () => (force ? "Stop and delete" : "Delete");
    // A session's worktree is kept unless this
    // box is ticked, except one applied with nothing done in it since,
    // which the server removes with the session.
    const discardWrap = document.createElement("label");
    discardWrap.className = "confirm-dialog-check";
    const discard = document.createElement("input");
    discard.type = "checkbox";
    discardWrap.append(discard, " Discard its worktree and branch");
    discardWrap.hidden = !row.worktree?.branch;

    const actions = document.createElement("div");
    actions.className = "confirm-dialog-actions";
    const cancel = document.createElement("button");
    cancel.type = "button";
    cancel.className = "dialog-button";
    cancel.textContent = "Cancel";
    const confirm = document.createElement("button");
    confirm.type = "button";
    confirm.className = "dialog-button danger";
    actions.append(cancel, confirm);

    // The wording reads the row as it is now, not as it was when the menu
    // opened: it is drawn here and again whenever a changed row lands
    // while the dialog is up (`upsertRow`, `setRows`).
    const describe = () => {
      const now = this.lastRows.find((r) => r.id === row.id) ?? row;
      const children = descendantsOf(this.lastRows, row.id);
      const busy = (r) => !!(r.running || r.awaiting);
      const ownTurn = busy(now);
      force = forced || ownTurn || children.some(busy);
      const name = document.createElement("strong");
      name.textContent = rowTitle(now);
      const agents = children.length === 1 ? "1 agent session" : `${children.length} agent sessions`;
      // A row waiting on a decision has no turn running: its approval is
      // what the delete ends. After a 409 with no busy row in view the
      // body adds nothing: the note under it already says something
      // started, whether this session's turn, a child agent's or a pending
      // approval.
      const running = children.filter((r) => r.running).length;
      const awaiting = children.filter((r) => r.state === "awaiting").length;
      let stops;
      if (ownTurn && now.running) stops = " Its running turn will be stopped first.";
      else if (ownTurn) stops = " Its pending approval will be denied first.";
      else if (running === 1) stops = " Its agent's running turn will be stopped first.";
      else if (running > 1) stops = " Its agents' running turns will be stopped first.";
      else if (!children.some(busy)) stops = "";
      else if (awaiting === 1) stops = " Its agent's pending approval will be denied first.";
      else stops = " Its agents' pending approvals will be denied first.";
      body.replaceChildren(
        "This permanently deletes the session \u201c",
        name,
        children.length ? `\u201d, its transcript and ${agents}.` : "\u201d and its transcript.",
        stops,
      );
      if (!pending) confirm.textContent = stopLabel();
    };
    dialog.append(heading, body, discardWrap, error, actions);
    scrim.appendChild(dialog);

    const rowEl = (id) => this.el.querySelector(`.session-row[data-id="${CSS.escape(id ?? "")}"]`);
    // After a delete the selected row takes focus (`focusId`, the
    // neighbour when the deleted row was selected), or New session when
    // no row is left; after a cancel, the opener or the row. It runs once:
    // the user's own delete reaches it first through `removeRow`, then
    // from the confirm handler.
    let closed = false;
    const close = (deleted = false, focusId = this.currentId) => {
      if (closed) return;
      closed = true;
      if (this.deleteDialog?.refresh === describe) {
        this.deleteDialog = null;
        this.render();
      }
      document.removeEventListener("keydown", onKey, true);
      scrim.remove();
      const target = deleted
        ? rowEl(focusId) ?? this.el.querySelector(".sidebar-top .nav-row")
        : opener?.isConnected
          ? opener
          : rowEl(row.id);
      target?.focus?.();
    };
    // While a delete is in flight the dialog cannot be dismissed: the
    // delete lands either way, and its failure must have a dialog to show in.
    let pending = false;
    const onKey = (e) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        if (!pending) close();
      } else if (e.key === "Tab") {
        // Focus stays inside the dialog while it is open.
        const stops = discardWrap.hidden ? [cancel, confirm] : [discard, cancel, confirm];
        const at = stops.indexOf(document.activeElement);
        e.preventDefault();
        stops[(at + (e.shiftKey ? -1 : 1) + stops.length) % stops.length].focus();
      }
    };
    cancel.addEventListener("click", () => close());
    scrim.addEventListener("mousedown", (e) => {
      if (e.target === scrim && !pending) close();
    });
    confirm.addEventListener("click", async () => {
      // A row landing while this is in flight may change `force`; the
      // outcome is judged by what this request sent.
      const sent = force;
      pending = true;
      confirm.disabled = true;
      cancel.disabled = true;
      error.hidden = true;
      try {
        await (this.cb.onDelete ?? (async () => {}))(row.id, sent, !discardWrap.hidden && discard.checked);
        close(true);
      } catch (err) {
        pending = false;
        confirm.disabled = false;
        cancel.disabled = false;
        // A 409 reads as a note, never the server's raw reason. An undo
        // refuses the delete under any force and no turn runs, so its note
        // leaves the button alone: once the undo ends a plain delete lands.
        // Any other 409 on a plain delete is a turn or an approval that
        // started meanwhile; on a forced one the stop did not go through,
        // and saying so keeps the retry from repeating the same note. No
        // current server sends that last one: `omnix serve` and the fake
        // server stop every turn under `?force=1` and refuse a forced
        // delete only for an undo, so only a test's intercepted route
        // reaches it.
        const refused = err?.status === 409;
        const undoing = refused && err.refused === "undo";
        const stopFailed = refused && !undoing && sent;
        if (undoing) {
          error.textContent = "An undo is running. Delete the session once it ends.";
        } else if (stopFailed) {
          error.textContent = "It could not be stopped, so nothing was deleted.";
        } else if (refused) {
          forced = true;
          error.textContent = "Something started, so deleting now stops it first.";
        } else {
          error.textContent = failureNote("delete", err);
        }
        // The body and the button follow the rows that landed meanwhile,
        // so the button always names what the next click sends.
        describe();
        error.classList.toggle("note", refused && !stopFailed);
        error.hidden = false;
        confirm.focus();
      }
    });
    describe();
    this.deleteDialog = { id: row.id, refresh: describe, close };
    this.render();
    document.addEventListener("keydown", onKey, true);
    document.body.appendChild(scrim);
    cancel.focus();
  }

  hasRow(id) {
    return this.lastRows.some((r) => r.id === id);
  }

  removeRow(id) {
    if (this.renaming?.id === id) this.renaming = null;
    if (this.rowMenu?.id === id) this.closeRowMenu();
    // Deleted elsewhere while its dialog is up: the dialog closes as a
    // delete would, with no error, and focus goes to the selected row, or
    // to the row beside the gone one when that was selected (app.js then
    // selects the same neighbour).
    const dialog = this.deleteDialog?.id === id ? this.deleteDialog : null;
    const next = dialog && this.currentId === id ? this.neighbourOf(id) : this.currentId;
    this.lastRows = this.lastRows.filter((r) => r.id !== id);
    if (this.currentId === id) this.currentId = null;
    this.render();
    dialog?.close(true, next);
  }

  /// The row to select once `id` is gone: the one below it in its own
  /// project group, else the one above, else the first session left.
  neighbourOf(id) {
    const gone = this.lastRows.find((r) => r.id === id);
    const others = groupByCwd(this.lastRows)
      .flatMap((g) => g.rows)
      .filter((r) => r.id !== id && !r.parent);
    if (!gone) return others[0]?.id ?? null;
    const group = groupByCwd(this.lastRows)
      .find((g) => (g.cwd ?? "") === (projectCwd(gone) ?? ""))
      .rows.filter((r) => !r.parent);
    const at = group.findIndex((r) => r.id === id);
    const pick = at === -1 ? group.find((r) => r.id !== id) : group[at + 1] ?? group[at - 1];
    return pick?.id ?? others[0]?.id ?? null;
  }

  // The account row (avatar, name and plan with a chevron, plus a
  // settings icon). The avatar holds the rail mark, Omnix's
  // own (DESIGN.md "Provider marks" keeps a vendor's mark
  // out of Omnix's footer), then "Omnix" and, on the same line, " · " and
  // the plan the signed in provider's own CLI named ("Max") or "API" for a
  // key (`GET /account`, a plan first, then an API key, then the local
  // server). A plan the CLI did not name shows nothing after the name
  // rather than a made up one.
  renderFooter() {
    const wrap = document.createElement("div");
    wrap.className = "sidebar-footer-wrap";

    const account = document.createElement("button");
    account.type = "button";
    account.className = "sidebar-footer";
    const avatar = document.createElement("span");
    avatar.className = "avatar";
    avatar.appendChild(railMark(16));
    const signedIn = primaryProvider(this.account);
    const text = document.createElement("span");
    text.className = "footer-text";
    const name = document.createElement("span");
    name.className = "footer-name";
    name.textContent = "Omnix";
    text.appendChild(name);
    const plan = planLabel(signedIn);
    if (plan) {
      const planEl = document.createElement("span");
      planEl.className = "footer-plan";
      planEl.textContent = ` \u00b7 ${plan}`;
      text.appendChild(planEl);
    }
    const chevron = svgIcon("chevron");
    chevron.classList.add("footer-chevron");
    account.append(avatar, text, chevron);
    account.addEventListener("click", () => (this.cb.onOpenAccountMenu ?? (() => {}))(account));

    const settingsBtn = iconButton("sliders", "Settings");
    settingsBtn.classList.add("footer-settings");
    settingsBtn.addEventListener("click", () => (this.cb.onOpenSettings ?? (() => {}))());

    wrap.append(account, settingsBtn);
    return wrap;
  }
}

// The tab chosen last, read once at start; Sessions when none was kept or
// the store cannot be read.
function readTab() {
  try {
    return globalThis.localStorage?.getItem(TAB_KEY) || SESSIONS;
  } catch {
    return SESSIONS;
  }
}

// The provider the account row speaks for: a signed in plan first, then an
// API key, then the local server.
function primaryProvider(account) {
  const list = (account?.providers ?? []).filter((p) => p && p.logged_in === true);
  return ["plan", "api", "local"].map((k) => list.find((p) => p.kind === k)).find(Boolean) ?? null;
}

// "Max" for `plan: "max"`, "API" for a key, nothing for the local server or
// a plan the CLI did not name.
function planLabel(provider) {
  if (!provider) return null;
  if (provider.kind === "api") return "API";
  const plan = typeof provider.plan === "string" ? provider.plan.trim() : "";
  if (provider.kind !== "plan" || !plan) return null;
  return plan.charAt(0).toUpperCase() + plan.slice(1);
}

function topRow(iconName, label, { onClick, disabled, title } = {}) {
  const li = document.createElement("li");
  const button = document.createElement("button");
  button.type = "button";
  button.className = "nav-row";
  if (disabled) {
    button.disabled = true;
    button.title = title ?? "";
  } else {
    button.addEventListener("click", onClick ?? (() => {}));
  }
  button.append(svgIcon(iconName), document.createTextNode(label));
  li.appendChild(button);
  return li;
}

function iconButton(iconName, label) {
  const b = document.createElement("button");
  b.type = "button";
  b.className = "icon-button";
  b.setAttribute("aria-label", label);
  b.appendChild(svgIcon(iconName));
  return b;
}

function svgIcon(name) {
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
    plus: '<path d="M8 3v10M3 8h10"/>',
    "plus-small": '<path d="M8 4v8M4 8h8"/>',
    artifacts: '<rect x="3" y="2" width="10" height="12" rx="1.5"/><path d="M5.5 5.5h5M5.5 8h5M5.5 10.5h3"/>',
    routines: '<circle cx="8" cy="8" r="5.5"/><path d="M8 5v3l2 1.5"/>',
    sliders: '<path d="M3 5h10M3 11h10"/><circle cx="6" cy="5" r="1.4" fill="currentColor" stroke="none"/><circle cx="10" cy="11" r="1.4" fill="currentColor" stroke="none"/>',
    folder: '<path d="M2.5 4.5h4l1.5 1.5h5.5v6.5h-11z"/>',
    search: '<circle cx="7" cy="7" r="4"/><path d="m12.5 12.5-2.5-2.5"/>',
    filter: '<path d="M2.5 3.5h11L9.5 8.5v4l-3 1.5v-5.5z"/>',
    chevron: '<path d="M4 6l4 4 4-4"/>',
    "chevron-small": '<path d="M4 6l4 4 4-4"/>',
    pin: '<path d="M6 2.5h4l-.5 4 2 2v1h-7v-1l2-2z"/><path d="M8 9.5v4"/>',
    more: '<circle cx="4" cy="8" r="1" fill="currentColor" stroke="none"/><circle cx="8" cy="8" r="1" fill="currentColor" stroke="none"/><circle cx="12" cy="8" r="1" fill="currentColor" stroke="none"/>',
  };
  svg.innerHTML = paths[name] ?? "";
  return svg;
}

// docs/omnix.md 4.10's `GET /sessions` row carries `cwd?`; a session created
// before this run of the app (or by a client that never sent one) has none,
// grouped under a single "No project" header rather than dropped.
//
// Newest first, as Claude's and Codex's own lists run, so a
// session just made (or renamed right after) is never hidden behind "Show N
// more". `GET /sessions` lists ids ascending and an id is its creation time
// (`apps/omnix/src/ids.rs`), so the newest is the last row; walking the list
// backwards also puts the project with the newest session on top.
// An archived row sits in the Archived section instead,
// and pinned rows come first in their project.
function groupByCwd(rows) {
  const byCwd = new Map();
  for (const row of [...rows].reverse()) {
    if (row.archived === true) continue;
    // A worktree session sits in the project
    // its worktree came from.
    const key = projectCwd(row) ?? "";
    if (!byCwd.has(key)) byCwd.set(key, []);
    byCwd.get(key).push(row);
  }
  const groups = [];
  for (const [cwd, groupRows] of byCwd) {
    groups.push({ cwd: cwd || null, name: cwd ? projectName(cwd) : "No project", rows: pinnedFirst(groupRows) });
  }
  return groups;
}

// What a row draws from its data: the state glyph, the title and the age.
// Shared by a fresh row and the repaint of one already in the list.
function paintRow(button, row) {
  const state = sessionState(row);
  const glyph = button.querySelector(":scope > .state-glyph");
  glyph.className = `state-glyph state-${state}`;
  // Only a text that changed is written: one set to itself still replaces
  // its node, and a repaint for a read mark or a flag changes no text.
  const mark = { awaiting: "?", running: "●", waiting: "●", error: "✗", done: "○", idle: "○" }[state];
  if (glyph.textContent !== mark) glyph.textContent = mark;
  glyph.title = {
    awaiting: "Awaiting approval",
    running: "Running",
    waiting: "Waiting for the usage limit",
    error: "Errored",
    done: "Done",
    idle: "Idle",
  }[state];
  // The unread dot and the pin.
  const dot = button.querySelector(":scope > .unread-dot");
  // Hidden by visibility, so a read row keeps the dot's column.
  if (dot) dot.classList.toggle("read", row.unread !== true);
  const pin = button.querySelector(":scope > .pin-glyph");
  if (pin) pin.hidden = row.pinned !== true;
  // A renaming row's title is the rename box, left alone.
  const title = button.querySelector(":scope > .title");
  if (title && title.textContent !== rowTitle(row)) title.textContent = rowTitle(row);
  // A worktree session's branch glyph.
  button.querySelector(":scope > .worktree-glyph")?.remove();
  const glyph2 = branchGlyph(row);
  if (glyph2 && title) title.after(glyph2);
  // A session row carries no age column, as in the Claude Code and Codex
  // desktop apps; the age is this row's title attribute (a hover tooltip).
  const age = formatAge(row.started_at);
  if (age) button.title = age;
  else button.removeAttribute("title");
}

// Every child agent row under `id`, at any depth: what a delete takes with
// it (the server's own `DELETE /sessions/{id}` walks `parent` the same way).
function descendantsOf(rows, id) {
  const out = [];
  let frontier = [id];
  while (frontier.length) {
    const next = rows.filter((r) => frontier.includes(r.parent));
    out.push(...next);
    frontier = next.map((r) => r.id);
  }
  return out;
}

function projectName(cwd) {
  const parts = String(cwd).split(/[\\/]+/).filter(Boolean);
  return parts.length ? parts[parts.length - 1] : cwd;
}

// This ignored the row's own `state`
// (docs/omnix.md 4.10) and derived a coarser one from `awaiting`/
// `running` alone, so an errored session never got the danger colour or the
// "Errored" glyph. `row.state` is read first; the two booleans stay as a
// fallback for a row shape that predates it.
function sessionState(row) {
  if (row.state) return row.state;
  if (row.awaiting === true) return "awaiting";
  if (row.running === true) return "running";
  return "idle";
}

function formatAge(iso) {
  if (!iso) return "";
  const then = new Date(iso).getTime();
  if (Number.isNaN(then)) return "";
  const minutes = Math.floor((Date.now() - then) / 60000);
  if (minutes < 1) return "now";
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours}h`;
  const days = Math.floor(hours / 24);
  if (days < 7) return `${days}d`;
  return `${Math.floor(days / 7)}w`;
}

// Search narrows a project's rows by title substring (case
// insensitive), filter narrows them by run state. Both apply together.
function filterRows(rows, query, filterState) {
  let out = rows;
  if (filterState && filterState !== "all") {
    out = out.filter((r) => sessionState(r) === filterState);
  }
  const q = (query ?? "").trim().toLowerCase();
  if (q) {
    out = out.filter((r) => (r.title ?? r.capability ?? r.id ?? "").toLowerCase().includes(q));
  }
  return out;
}

function remainingCount(group, key, expanded, searchQuery, filterState) {
  if (expanded.has(key)) return 0;
  const topLevel = group.rows.filter((r) => !r.parent);
  const filtered = filterRows(topLevel, searchQuery.get(key), filterState.get(key) ?? "all");
  return Math.max(0, filtered.length - SHOWN_PER_GROUP);
}

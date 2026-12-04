// The sidebar's search box over every session's log
// (`GET /search`, no model call), its hits grouped by session, and opening
// a hit's session scrolled to its item (docs/omnix.md 4.10).
//
// The box sits at the top of the sidebar, kept across the sidebar's
// rebuilds as one element (`sidebar.js` re-inserts it, as it does the
// plugin slot). It asks 200 ms after the last key, and an answer that comes
// back after the query moved on is dropped. While it holds a query the
// sidebar shows the hits in place of its projects.

const DEBOUNCE_MS = 200;
const KIND_LABELS = { user: "You", assistant: "Reply", "tool.call": "Call", "tool.result": "Result" };

export class SessionSearch {
  // `search(q)` resolves to `{hits}`; `onOpen(session, seq)` opens a hit;
  // `onActive(active)` says when the box starts or stops holding a query.
  constructor({ search, onOpen, onActive }) {
    this.search = search;
    this.onOpen = onOpen ?? (() => {});
    this.onActive = onActive ?? (() => {});
    this.query = "";
    this.asked = 0;
    this.timer = null;
    this.el = document.createElement("div");
    this.el.className = "sidebar-search";
    this.input = document.createElement("input");
    this.input.type = "search";
    this.input.className = "sidebar-search-input";
    this.input.placeholder = "Search sessions";
    this.input.setAttribute("aria-label", "Search every session");
    this.input.addEventListener("input", () => this.changed());
    this.input.addEventListener("keydown", (e) => this.onKey(e));
    this.results = document.createElement("div");
    this.results.className = "search-results";
    this.results.setAttribute("role", "list");
    this.results.setAttribute("aria-label", "Search hits");
    this.results.hidden = true;
    this.results.addEventListener("keydown", (e) => this.onResultsKey(e));
    this.el.append(this.input, this.results);
  }

  get active() {
    return this.query.length > 0;
  }

  focus() {
    this.input.focus();
    this.input.select();
  }

  clear() {
    this.input.value = "";
    this.changed();
  }

  changed() {
    const query = this.input.value.trim();
    const was = this.active;
    this.query = query;
    clearTimeout(this.timer);
    this.asked += 1;
    if (!query) {
      this.results.hidden = true;
      this.results.replaceChildren();
    } else {
      this.timer = setTimeout(() => this.ask(query), DEBOUNCE_MS);
    }
    if (was !== this.active) this.onActive(this.active);
  }

  async ask(query) {
    const asked = this.asked;
    let answer;
    try {
      answer = await this.search(query);
    } catch (err) {
      if (asked !== this.asked) return;
      this.draw([], query, err?.reason ?? String(err));
      return;
    }
    // Typed on meanwhile: this answer is for a query no longer shown.
    if (asked !== this.asked) return;
    const older = Object.keys(answer?.oldest_indexed ?? {}).length;
    this.draw(Array.isArray(answer?.hits) ? answer.hits : [], query, null, older, answer?.failed ?? []);
  }

  /// `older`: how many searched sessions dropped their
  /// oldest items under the index cap, said after the hits.
  /// `failed`: the folders of a filtered search that
  /// did not answer, named after the hits or in the empty state.
  draw(hits, query, error, older = 0, failed = []) {
    this.results.hidden = false;
    this.results.replaceChildren();
    if (error || hits.length === 0) {
      const empty = document.createElement("p");
      empty.className = "search-empty";
      empty.textContent = error ? `Search failed: ${error}` : "No session holds those words";
      this.results.appendChild(empty);
      if (!error) this.noteOlder(older);
      this.noteFailed(failed);
      return;
    }
    for (const group of groupHits(hits)) {
      const section = document.createElement("section");
      section.className = "search-group";
      section.setAttribute("role", "listitem");
      const title = document.createElement("h3");
      title.className = "search-group-title";
      title.textContent = group.title || "New session";
      section.appendChild(title);
      for (const hit of group.hits) {
        const button = document.createElement("button");
        button.type = "button";
        button.className = "search-hit";
        button.dataset.session = group.session;
        button.dataset.seq = String(hit.seq ?? "");
        const kind = document.createElement("span");
        kind.className = "search-hit-kind";
        kind.textContent = KIND_LABELS[hit.kind] ?? "Item";
        const text = document.createElement("span");
        text.className = "search-hit-snippet";
        text.appendChild(markMatches(String(hit.snippet ?? ""), query));
        button.append(kind, text);
        button.addEventListener("click", () => this.onOpen(group.session, hit.seq));
        section.appendChild(button);
      }
      this.results.appendChild(section);
    }
    this.noteOlder(older);
    this.noteFailed(failed);
  }

  noteFailed(failed) {
    if (!failed || failed.length === 0) return;
    const names = failed.map((cwd) => String(cwd).split(/[\\/]+/).filter(Boolean).pop() ?? cwd);
    const note = document.createElement("p");
    note.className = "search-empty search-failed";
    note.textContent = `Could not search ${names.join(", ")}`;
    this.results.appendChild(note);
  }

  noteOlder(older) {
    if (older <= 0) return;
    const note = document.createElement("p");
    note.className = "search-empty search-older";
    note.textContent = `Older items of ${older} session${older === 1 ? "" : "s"} are not indexed`;
    this.results.appendChild(note);
  }

  onKey(e) {
    if (e.key === "Escape" && this.input.value) {
      e.preventDefault();
      e.stopPropagation();
      this.clear();
    } else if (e.key === "ArrowDown") {
      const first = this.results.querySelector(".search-hit");
      if (first) {
        e.preventDefault();
        first.focus();
      }
    } else if (e.key === "Enter") {
      const first = this.results.querySelector(".search-hit");
      if (first) {
        e.preventDefault();
        first.click();
      }
    }
  }

  onResultsKey(e) {
    const hits = [...this.results.querySelectorAll(".search-hit")];
    const at = hits.indexOf(document.activeElement);
    if (at === -1) return;
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      const next = at + (e.key === "ArrowDown" ? 1 : -1);
      if (next < 0) this.input.focus();
      else hits[Math.min(next, hits.length - 1)].focus();
    } else if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      this.input.focus();
    }
  }
}

/// The hits under their sessions, each session where its best hit ranks
/// (the server's order), its hits in rank order under it.
export function groupHits(hits) {
  const groups = new Map();
  for (const hit of hits) {
    const session = typeof hit?.session === "string" ? hit.session : null;
    if (!session) continue;
    if (!groups.has(session)) {
      groups.set(session, { session, title: typeof hit.title === "string" ? hit.title : null, hits: [] });
    }
    groups.get(session).hits.push(hit);
  }
  return [...groups.values()];
}

/// `snippet` with every word a query word starts wrapped in `<mark>`, built
/// from text nodes only, so a snippet never becomes markup.
export function markMatches(snippet, query) {
  const words = (query.toLowerCase().match(/[\p{L}\p{N}_]+/gu) ?? []).filter((w) => w.length >= 2);
  const out = document.createDocumentFragment();
  const re = /[\p{L}\p{N}_]+/gu;
  let last = 0;
  for (const m of snippet.matchAll(re)) {
    const word = m[0].toLowerCase();
    if (!words.some((w) => word.startsWith(w))) continue;
    if (m.index > last) out.appendChild(document.createTextNode(snippet.slice(last, m.index)));
    const mark = document.createElement("mark");
    mark.textContent = m[0];
    out.appendChild(mark);
    last = m.index + m[0].length;
  }
  if (last < snippet.length) out.appendChild(document.createTextNode(snippet.slice(last)));
  return out;
}

/// Tags the transcript line an item just drew with its `seq`, so a search
/// hit can find it: `before` is the line that was last before the item.
export function tagSeq(line, before, seq) {
  if (seq == null || !line || line === before || !line.dataset) return;
  line.dataset.seq = String(seq);
}

/// Scrolls `container` to the line drawn for `seq`, or the nearest line
/// drawn before it (a result fills its call's card, which an earlier item
/// drew), and outlines it for a moment; false when none is found.
export function scrollToSeq(container, seq) {
  let best = null;
  let bestSeq = -1;
  for (const el of container.querySelectorAll("[data-seq]")) {
    const at = Number(el.dataset.seq);
    if (at <= seq && at > bestSeq) {
      best = el;
      bestSeq = at;
    }
  }
  if (!best) return false;
  best.scrollIntoView({ block: "center" });
  best.classList.add("search-target");
  setTimeout(() => best.classList.remove("search-target"), 1600);
  return true;
}

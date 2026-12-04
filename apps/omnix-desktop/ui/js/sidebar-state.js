// What a session row's own state adds to the sidebar and
// the header (docs/omnix.md 4.10): Pin and Archive in the row and title
// menus, pinned rows first within a project, the Archived section, the
// unread mark and when the open session counts as read, the usage limit
// wait's countdown, and the Usage table.

/// `items` (`menu.js`'s `sessionActions`) with Pin or Unpin and Archive or
/// Unarchive for `row`, and Usage when `usage` is given, put before the
/// danger item (Delete), which stays last under its separator.
export function withFlags(items, row, { setFlag, usage } = {}) {
  if (!row || !setFlag) return items;
  const extra = [
    { label: row.pinned ? "Unpin" : "Pin", run: () => setFlag(row.id, row.pinned ? "unpin" : "pin") },
    {
      label: row.archived ? "Unarchive" : "Archive",
      run: () => setFlag(row.id, row.archived ? "unarchive" : "archive"),
    },
  ];
  if (usage) extra.push({ label: "Usage", run: () => usage(row.id) });
  const at = items.findIndex((i) => i.danger);
  const out = [...items];
  out.splice(at === -1 ? out.length : at, 0, ...extra);
  return out;
}

/// `rows` with the pinned ones first, each part keeping its order.
export function pinnedFirst(rows) {
  return [...rows.filter((r) => r.pinned === true), ...rows.filter((r) => r.pinned !== true)];
}

/// The rows a project lists, and the ones its Archived section holds.
export function splitArchived(rows) {
  const live = [];
  const archived = [];
  for (const row of rows) (row.archived === true ? archived : live).push(row);
  return { live, archived };
}

/// When the open session counts as read: the transcript's foot shows in
/// a visible window. `post(id, seq)` sends `POST .../read`; each session's
/// highest posted `seq` is remembered, so a seq already sent is not sent
/// again, and the posts of one burst of items wait `delayMs` for the last.
export class ReadMarker {
  constructor(post, delayMs = 300) {
    this.post = post;
    this.delayMs = delayMs;
    this.sent = new Map();
    this.pending = new Map();
    this.timers = new Map();
  }

  // `id`'s transcript drew up to `seq`; `footShows` whether its foot is
  // on screen in a visible window now.
  seen(id, seq, footShows) {
    if (!id || typeof seq !== "number" || !footShows) return;
    if (seq <= (this.sent.get(id) ?? 0) || seq <= (this.pending.get(id) ?? 0)) return;
    this.pending.set(id, seq);
    clearTimeout(this.timers.get(id));
    this.timers.set(
      id,
      setTimeout(() => {
        this.timers.delete(id);
        const at = this.pending.get(id);
        this.pending.delete(id);
        if (at == null || at <= (this.sent.get(id) ?? 0)) return;
        this.sent.set(id, at);
        Promise.resolve(this.post(id, at)).catch(() => {
          // Not read after all: a later sighting tries again.
          if (this.sent.get(id) === at) this.sent.delete(id);
        });
      }, this.delayMs),
    );
  }

  forget(id) {
    clearTimeout(this.timers.get(id));
    this.timers.delete(id);
    this.pending.delete(id);
    this.sent.delete(id);
  }
}

/// A countdown in the clients' words: `2h 5m` from an hour on, `5m 10s`
/// under it, `40s` under a minute.
export function countdown(secs) {
  const s = Math.max(0, Math.floor(secs));
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  if (h > 0) return `${h}h ${m}m`;
  if (m > 0) return `${m}m ${s % 60}s`;
  return `${s % 60}s`;
}

/// The wait banner's sentence for `until` (unix seconds) as of `nowMs`,
/// the clock read each time it is drawn.
export function waitText(until, nowMs = Date.now()) {
  const at = new Date(until * 1000);
  const hh = String(at.getHours()).padStart(2, "0");
  const mm = String(at.getMinutes()).padStart(2, "0");
  return `Waiting for the usage limit to reset at ${hh}:${mm} (in ${countdown(until - nowMs / 1000)})`;
}

/// A `usage` item's cache share, floored, as the status line reads it;
/// null with nothing read from the cache.
export function cacheHit(usage) {
  if (!usage || typeof usage !== "object") return null;
  const n = (k) => (typeof usage[k] === "number" ? usage[k] : 0);
  const prompt = n("input") + n("cache_read") + n("cache_write");
  return n("cache_read") > 0 && prompt > 0 ? Math.floor((n("cache_read") * 100) / prompt) : null;
}

/// `GET /sessions/{id}/usage` as a dialog: the total, then a table per
/// fold that has rows, Close and Escape closing it, focus back to where it
/// was.
export function openUsageDialog(body, title) {
  const opener = document.activeElement;
  const scrim = document.createElement("div");
  scrim.className = "dialog-scrim";
  const dialog = document.createElement("div");
  dialog.className = "confirm-dialog usage-dialog";
  dialog.setAttribute("role", "dialog");
  dialog.setAttribute("aria-modal", "true");
  dialog.setAttribute("aria-labelledby", "usage-dialog-title");
  const heading = document.createElement("h2");
  heading.id = "usage-dialog-title";
  heading.className = "confirm-dialog-title";
  heading.textContent = title ? `Usage of ${title}` : "Usage";
  dialog.appendChild(heading);
  const total = body?.total ?? {};
  const summary = document.createElement("p");
  summary.className = "confirm-dialog-body";
  const hit = typeof total.cache_hit === "number" ? ` · cache ${total.cache_hit}% hit` : "";
  summary.textContent = `${figureText(total)}${hit}`;
  dialog.appendChild(summary);
  for (const [list, key, caption] of [
    ["by_model", "model", "By model"],
    ["by_skill", "skill", "By skill"],
    ["by_agent", "agent", "By agent"],
    ["by_mcp_server", "server", "By MCP server"],
  ]) {
    const rows = Array.isArray(body?.[list]) ? body[list] : [];
    if (rows.length) dialog.appendChild(usageTable(rows, key, caption));
  }
  const actions = document.createElement("div");
  actions.className = "confirm-dialog-actions";
  const close = document.createElement("button");
  close.type = "button";
  close.className = "dialog-button";
  close.textContent = "Close";
  actions.appendChild(close);
  dialog.appendChild(actions);
  scrim.appendChild(dialog);
  const done = () => {
    document.removeEventListener("keydown", onKey, true);
    scrim.remove();
    opener?.focus?.();
  };
  const onKey = (e) => {
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      done();
    } else if (e.key === "Tab") {
      e.preventDefault();
      close.focus();
    }
  };
  close.addEventListener("click", done);
  scrim.addEventListener("mousedown", (e) => {
    if (e.target === scrim) done();
  });
  document.addEventListener("keydown", onKey, true);
  document.body.appendChild(scrim);
  close.focus();
  return { el: scrim, close: done };
}

function figureText(f) {
  const n = (k) => (typeof f?.[k] === "number" ? f[k] : 0);
  const cost = typeof f?.cost_usd === "number" ? `$${f.cost_usd.toFixed(4)}` : "plan";
  return `${n("input")} in · ${n("output")} out · ${n("cache_read")} cache read · ${n("cache_write")} cache write · ${cost}`;
}

function usageTable(rows, key, caption) {
  const table = document.createElement("table");
  table.className = "usage-table";
  const cap = document.createElement("caption");
  cap.textContent = caption;
  table.appendChild(cap);
  const head = document.createElement("tr");
  for (const label of ["", "Input", "Output", "Cache read", "Cache write", "Cost"]) {
    const th = document.createElement("th");
    th.scope = "col";
    th.textContent = label;
    head.appendChild(th);
  }
  const thead = document.createElement("thead");
  thead.appendChild(head);
  table.appendChild(thead);
  const tbody = document.createElement("tbody");
  for (const row of rows) {
    const tr = document.createElement("tr");
    const name = document.createElement("th");
    name.scope = "row";
    name.textContent = typeof row[key] === "string" ? row[key] : "Other";
    if (key === "agent" && typeof row.sessions === "number") name.textContent += ` (${row.sessions})`;
    tr.appendChild(name);
    for (const k of ["input", "output", "cache_read", "cache_write"]) {
      const td = document.createElement("td");
      td.textContent = String(typeof row[k] === "number" ? row[k] : 0);
      tr.appendChild(td);
    }
    const cost = document.createElement("td");
    cost.textContent = typeof row.cost_usd === "number" ? `$${row.cost_usd.toFixed(4)}` : "plan";
    tr.appendChild(cost);
    tbody.appendChild(tr);
  }
  table.appendChild(tbody);
  return table;
}

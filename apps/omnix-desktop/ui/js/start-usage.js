// The usage panel on the empty session screen: each provider's
// latest rate-limit windows with utilization and reset time, a history over
// 7 days, 30 days or all time (sessions, tokens, active days, peak hour,
// favourite model, a sessions per day heatmap) and the last session's
// totals. It reads `GET /sessions` rows only (`rate_limits`, `tokens`,
// `cost_usd`, `model`, `started_at`, `ended_at`, `running`), so no server
// route is involved. The server writes `started_at` and `ended_at` as unix
// seconds in a string and some fixtures as ISO text; `parseTime` reads
// both. The setting is on unless the person turned it off in Settings >
// Appearance; it lives in this browser's storage, since the desktop
// settings file has no key for it.

import { modelDisplayName } from "./composer.js";
import { providerName } from "./settings-model.js";

const KEY = "omnix:start-usage";
const RANGE_KEY = "omnix:start-usage-range";
const VIEW_KEY = "omnix:start-usage-view";
const LEDGER_KEY = "omnix:usage-ledger";
const LEDGER_DAYS = 400;
const RANGES = ["7", "30", "all"];
const DAY = 24 * 3600;

const WINDOWS = {
  five_hour: "5-hour limit",
  seven_day: "Weekly limit",
  seven_day_opus: "Weekly Opus limit",
  seven_day_sonnet: "Weekly Sonnet limit",
  requests: "Request limit",
  tokens: "Token limit",
  "input-tokens": "Input token limit",
  "output-tokens": "Output token limit",
};

function store(given) {
  try {
    return given ?? globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

export function startUsageOn(storage) {
  try {
    return store(storage)?.getItem(KEY) !== "0";
  } catch {
    return true;
  }
}

export function setStartUsageOn(on, storage) {
  try {
    store(storage)?.setItem(KEY, on ? "1" : "0");
  } catch {
    // Blocked storage: the panel stays on.
  }
}

// The history's range, 7 days, 30 days or all time; 30 until chosen.
export function startUsageRange(storage) {
  try {
    const v = store(storage)?.getItem(RANGE_KEY);
    return RANGES.includes(v) ? v : "30";
  } catch {
    return "30";
  }
}

export function setStartUsageRange(range, storage) {
  try {
    store(storage)?.setItem(RANGE_KEY, RANGES.includes(range) ? range : "30");
  } catch {
    // Blocked storage: the range stays 30 days.
  }
}

// The history's view, the overview or the per-model table.
export function startUsageView(storage) {
  try {
    return store(storage)?.getItem(VIEW_KEY) === "models" ? "models" : "overview";
  } catch {
    return "overview";
  }
}

export function setStartUsageView(view, storage) {
  try {
    store(storage)?.setItem(VIEW_KEY, view === "models" ? "models" : "overview");
  } catch {
    // Blocked storage: the view stays the overview.
  }
}

// Unix seconds from a row's time: a number, a string of digits (the
// server's own format) or ISO text; null when it is none of them.
export function parseTime(v) {
  if (typeof v === "number") return Number.isFinite(v) ? v : null;
  if (typeof v !== "string" || !v) return null;
  const secs = /^\d+$/.test(v) ? Number(v) : Date.parse(v) / 1000;
  return Number.isFinite(secs) ? secs : null;
}

// A session that has drawn nothing: the transcript holds only the plugin
// chat slot every opened session mounts, and nothing a plugin drew in its
// empty-state slot (the plugin's own empty screen wins; its end slot sits
// after a reply and says nothing about an empty session).
export function transcriptEmpty(el) {
  return [...el.children].every((c) => c.classList.contains("plugin-chat") && !c.children[0]?.querySelector(".plugin-chat-slot"));
}

// A top level session, not a spawned agent or a command child.
const topLevel = (r) => (r.kind ?? "session") === "session" && !r.parent;

function windowName(w) {
  if (typeof w !== "string" || !w) return "Usage limit";
  return WINDOWS[w] ?? `${w.replace(/[_-]+/g, " ").replace(/^./, (c) => c.toUpperCase())} limit`;
}

// A time today, the weekday and time within the week, the date a week out.
function resetLabel(secs, now) {
  const at = new Date(secs * 1000);
  const time = at.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", hour12: false });
  if (at.toDateString() === new Date(now * 1000).toDateString()) return `resets ${time}`;
  if (secs - now >= 6 * DAY) return `resets ${at.toLocaleDateString([], { day: "numeric", month: "short" })} ${time}`;
  return `resets ${at.toLocaleDateString([], { weekday: "short" })} ${time}`;
}

// The moment a row's report was current: a running session is now.
function reportedAt(row) {
  return row.running ? Infinity : (parseTime(row.ended_at) ?? parseTime(row.started_at) ?? 0);
}

// Each provider's latest `rate_limit` data: the newest report wins.
function latestLimits(rows) {
  const latest = new Map();
  for (const row of [...rows].sort((a, b) => reportedAt(a) - reportedAt(b))) {
    for (const [id, limit] of Object.entries(row.rate_limits ?? {})) if (limit && typeof limit === "object") latest.set(id, limit);
  }
  return latest;
}

// One group per provider, its windows under it. The provider's own
// `window` carries the reset time and the status; `windows` adds the others
// it reported, utilization only. A reset already past reads as lifted for
// that window alone.
export function usageGroups(rows, now) {
  const groups = [];
  for (const [id, limit] of latestLimits(rows)) {
    const own = limit.window;
    const lifted = typeof limit.resets_at === "number" && limit.resets_at <= now;
    const flagged = limit.status === "rejected" || limit.status === "warning";
    const used = { ...(limit.windows && typeof limit.windows === "object" ? limit.windows : {}) };
    if (typeof limit.utilization === "number") used[own] = limit.utilization;
    const windows = [];
    for (const w of new Set([own, ...Object.keys(used)])) {
      const mine = w === own;
      const status = mine && !lifted ? limit.status : null;
      let pct = typeof used[w] === "number" ? Math.round((mine && lifted ? 0 : used[w]) * 100) : null;
      let label = pct == null ? null : `${pct}%`;
      let width = pct;
      if (pct == null) {
        if (mine && lifted && flagged) {
          pct = 0;
          label = "0%";
          width = 0;
        } else if (status === "rejected") {
          label = "limit reached";
          width = 100;
        } else if (status === "warning") {
          label = "near limit";
          width = null;
        } else continue;
      }
      windows.push({
        window: windowName(w),
        word: !label.endsWith("%"),
        label,
        width: width == null ? null : Math.min(width, 100),
        level: status === "rejected" ? "hit" : status === "warning" || pct >= 80 ? "high" : "ok",
        reset: !mine || typeof limit.resets_at !== "number" ? "" : lifted ? "reset" : resetLabel(limit.resets_at, now),
      });
    }
    if (windows.length) groups.push({ provider: providerName(id), windows });
  }
  return groups;
}

// The next local midnight after `now`, unix seconds: the day the panel
// counts rolls over then, with no event to say so.
export function nextMidnight(now) {
  const d = new Date(now * 1000);
  return new Date(d.getFullYear(), d.getMonth(), d.getDate() + 1).getTime() / 1000;
}

// The next reset still ahead among the latest reports, unix seconds.
function nextReset(rows, now) {
  let next = null;
  for (const limit of latestLimits(rows).values()) {
    if (typeof limit.resets_at === "number" && limit.resets_at > now && (next == null || limit.resets_at < next)) next = limit.resets_at;
  }
  return next;
}

// The ledger: one small entry per session id seen, kept in this browser's
// storage under `omnix:usage-ledger`, so a deleted session (its run and its
// children are removed from the server) keeps its day in the history. Keyed
// by id, so seeing a row again only updates its entry. Entries older than
// 400 days are dropped.
const ledgers = new WeakMap();

const isObject = (v) => v !== null && typeof v === "object" && !Array.isArray(v);

// The stored ledger for one storage object: a plain object of entries, each
// a plain object with a finite start time; anything else is dropped, and a
// corrupt string reads as empty. Parsed again only when the string changes;
// `dirty` marks entries merged in memory and not yet written.
function readLedger(storage) {
  const where = store(storage);
  if (!where) throw new Error("no storage");
  const raw = where.getItem(LEDGER_KEY) ?? null;
  const kept = ledgers.get(where);
  if (kept && kept.raw === raw) return kept;
  const parsed = {};
  try {
    const v = raw ? JSON.parse(raw) : null;
    if (isObject(v) && v.v === 1 && isObject(v.s)) {
      for (const [id, e] of Object.entries(v.s)) {
        if (isObject(e) && Number.isFinite(e.t)) {
          parsed[id] = { t: e.t, turns: Number(e.turns) || 0, tokens: Number(e.tokens) || 0, model: typeof e.model === "string" ? e.model : null, top: e.top !== false };
        }
      }
    }
  } catch {
    // Corrupt text: the ledger starts again.
  }
  const fresh = { raw, parsed, dirty: false };
  ledgers.set(where, fresh);
  return fresh;
}

// Merges what `rows` report into the ledger and answers its entries. With
// `write` (the default) it then writes it if anything is unwritten; painting
// merges without writing, so a burst of repaints costs no write and the
// caller's own flush writes once. Throws when there is no storage.
export function recordLedger(rows, now, storage, write = true) {
  const record = readLedger(storage);
  const ledger = record.parsed;
  let changed = false;
  const live = new Set();
  for (const r of rows) {
    const t = parseTime(r.started_at);
    if (t == null || !r.id) continue;
    live.add(r.id);
    if (t < now - LEDGER_DAYS * DAY) continue;
    const entry = { t, turns: r.turns || 0, tokens: r.tokens || 0, model: r.model ?? null, top: topLevel(r) };
    if (JSON.stringify(ledger[r.id]) !== JSON.stringify(entry)) {
      ledger[r.id] = entry;
      changed = true;
    }
  }
  for (const [id, e] of Object.entries(ledger)) {
    if (e.t < now - LEDGER_DAYS * DAY) {
      delete ledger[id];
      changed = true;
    }
  }
  if (changed) record.dirty = true;
  if (write && record.dirty) {
    try {
      const raw = JSON.stringify({ v: 1, s: ledger });
      store(storage)?.setItem(LEDGER_KEY, raw);
      record.raw = raw;
      record.dirty = false;
    } catch {
      // Blocked or full storage: the history keeps the live rows.
    }
  }
  return { ledger, live };
}

// `rows` with the sessions the ledger remembers and the server no longer
// lists added back as rows of their own, built only here, when painting.
export function withLedger(rows, now, storage) {
  let seen;
  try {
    seen = recordLedger(rows, now, storage, false);
  } catch {
    return rows;
  }
  const { ledger, live } = seen;
  const gone = Object.entries(ledger)
    .filter(([id]) => !live.has(id))
    .map(([id, e]) => ({
      id,
      kind: e.top ? "session" : "agent",
      parent: e.top ? null : "removed",
      started_at: String(e.t),
      turns: e.turns,
      tokens: e.tokens,
      model: e.model,
      ledger: true,
      rate_limits: {},
    }));
  return gone.length ? [...rows, ...gone] : rows;
}

const dayStart = (secs) => {
  const d = new Date(secs * 1000);
  return new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
};

// Over `range` (`"7"`, `"30"` or `"all"`): the last 7 or 30 calendar days
// ending today, the same days the heatmap counts. Sessions, messages (the
// `turns` of each), active days and peak hour come from top-level sessions,
// tokens from every row in range (a spawned child's spend is the session's),
// then the favourite model, a table per model, and a session count per day
// for the last 30 days whatever the range. Null with no session at all.
export function history(rows, now, range = "30") {
  const timed = rows.filter((r) => parseTime(r.started_at) != null);
  const mine = timed.filter(topLevel);
  if (!mine.length) return null;
  const today = dayStart(now);
  const t0 = new Date(today);
  const from = range === "all" ? -Infinity : new Date(t0.getFullYear(), t0.getMonth(), t0.getDate() - (Number(range) - 1)).getTime();
  // A row dated ahead of now counts as today.
  const when = (r) => Math.min(parseTime(r.started_at), now);
  const inRange = (r) => dayStart(when(r)) >= from;
  const days = new Set();
  const hours = new Array(24).fill(0);
  const models = new Map();
  let sessions = 0;
  let messages = 0;
  const model = (id) => {
    if (!models.has(id)) models.set(id, { id, sessions: 0, tokens: 0 });
    return models.get(id);
  };
  for (const r of mine) {
    if (!inRange(r)) continue;
    sessions += 1;
    messages += r.turns || 0;
    days.add(dayStart(when(r)));
    hours[new Date(when(r) * 1000).getHours()] += 1;
    model(r.model || "").sessions += 1;
  }
  let tokens = 0;
  for (const r of timed) {
    if (!inRange(r)) continue;
    tokens += r.tokens || 0;
    model(r.model || "").tokens += r.tokens || 0;
  }
  const peak = Math.max(...hours);
  const table = [...models.values()]
    .sort((a, b) => b.tokens - a.tokens || b.sessions - a.sessions)
    .map((m) => ({ name: m.id ? modelDisplayName(m.id) : "Unknown model", sessions: m.sessions, tokens: m.tokens, share: 0 }));
  // Whole percents that add up to 100: each share rounded down, the rest
  // handed to the largest remainders, the table's order breaking a tie.
  if (tokens) {
    const exact = table.map((m) => (m.tokens / tokens) * 100);
    table.forEach((m, i) => (m.share = Math.floor(exact[i])));
    let left = 100 - table.reduce((n, m) => n + m.share, 0);
    for (const i of exact.map((e, i) => [e - Math.floor(e), i]).sort((a, b) => b[0] - a[0] || a[1] - b[1]).map((x) => x[1])) {
      if (left-- <= 0) break;
      table[i].share += 1;
    }
  }
  const top = [...models.values()].filter((m) => m.id).sort((a, b) => b.sessions - a.sessions || b.tokens - a.tokens)[0];
  const perDay = new Array(30).fill(0);
  for (const r of mine) {
    const idx = 29 - Math.round((today - dayStart(when(r))) / (DAY * 1000));
    if (idx >= 0 && idx < 30) perDay[idx] += 1;
  }
  const busiest = Math.max(...perDay);
  const at = busiest ? perDay.indexOf(busiest) : -1;
  return {
    sessions,
    messages,
    tokens,
    activeDays: days.size,
    peakHour: peak ? `${String(hours.indexOf(peak)).padStart(2, "0")}:00` : "none",
    model: top && top.sessions ? modelDisplayName(top.id) : "none",
    models: table,
    perDay,
    busiest: at < 0 ? null : { count: busiest, date: new Date(today + (at - 29) * DAY * 1000).toLocaleDateString([], { day: "numeric", month: "short" }) },
  };
}

// The newest top level session that did any work. A session only the ledger
// remembers is left out: it has no cost to show beside its tokens.
export function lastSession(rows, now = Infinity) {
  return (
    rows
      .filter((r) => topLevel(r) && !r.ledger && r.tokens > 0 && (parseTime(r.started_at) ?? 0) <= now)
      .sort((a, b) => (parseTime(b.started_at) ?? 0) - (parseTime(a.started_at) ?? 0))[0] ?? null
  );
}

function span(cls, text) {
  const el = document.createElement("span");
  el.className = cls;
  el.textContent = text;
  return el;
}

function div(cls) {
  const el = document.createElement("div");
  el.className = cls;
  return el;
}

// The heatmap level of a day's session count against the busiest day.
function level(n, max) {
  if (!n) return 0;
  const r = n / max;
  return r <= 0.25 ? 1 : r <= 0.5 ? 2 : r <= 0.75 ? 3 : 4;
}

const RANGE_LABELS = { 7: "7d", 30: "30d", all: "All" };
const VIEWS = [
  ["overview", "Overview"],
  ["models", "Models"],
];

// A pressed-state group of buttons: `kind` names the data attribute.
function segmentedControl(label, kind, options, current, onPress) {
  const control = div(`su-${kind}`);
  control.setAttribute("role", "group");
  control.setAttribute("aria-label", label);
  for (const [value, text] of options) {
    const button = document.createElement("button");
    button.type = "button";
    button.className = `su-${kind}-button`;
    button.textContent = text;
    button.dataset[kind] = value;
    button.setAttribute("aria-pressed", String(value === current));
    button.addEventListener("click", () => onPress?.(value));
    control.appendChild(button);
  }
  return control;
}

function cell(tag, text, cls) {
  const el = document.createElement(tag);
  if (cls) el.className = cls;
  el.textContent = text;
  return el;
}

// The per-model table for the range: sessions, tokens and the share of the
// range's tokens, biggest first.
function drawModels(past) {
  const table = document.createElement("table");
  table.className = "su-models";
  table.setAttribute("aria-label", "Usage by model");
  const head = document.createElement("tr");
  head.className = "su-model-head";
  for (const [text, cls] of [["Model", "su-model-name"], ["Sessions", "su-model-n"], ["Tokens", "su-model-n"], ["Share", "su-model-n"]]) {
    const th = cell("th", text, cls);
    th.setAttribute("scope", "col");
    head.appendChild(th);
  }
  table.appendChild(head);
  for (const m of past.models) {
    const row = document.createElement("tr");
    row.className = "su-model-row";
    row.append(cell("td", m.name, "su-model-name"), cell("td", String(m.sessions), "su-model-n"), cell("td", m.tokens.toLocaleString("en-US"), "su-model-n"), cell("td", `${m.share}%`, "su-model-n"));
    table.appendChild(row);
  }
  return table;
}

function drawHistory(past, { range, view, onRange, onView }) {
  const block = div("su-group su-history");
  const head = div("su-history-head");
  const heading = document.createElement("h2");
  heading.className = "su-heading";
  heading.textContent = "History";
  const controls = div("su-controls");
  controls.append(
    segmentedControl("History view", "view", VIEWS, view, onView),
    segmentedControl("History range", "range", RANGES.map((r) => [r, RANGE_LABELS[r]]), range, onRange),
  );
  head.append(heading, controls);
  block.appendChild(head);
  if (view === "models") {
    block.appendChild(drawModels(past));
  } else {
    const facts = [
      ["Sessions", String(past.sessions)],
      ["Messages", String(past.messages)],
      ["Tokens", past.tokens.toLocaleString("en-US")],
      ["Active days", String(past.activeDays)],
      ["Peak hour", past.peakHour],
      ["Favourite model", past.model],
    ];
    for (const [label, value] of facts) {
      const row = div("su-stat");
      row.append(span("su-stat-label", label), span("su-stat-value", value));
      block.appendChild(row);
    }
    const heat = div("su-heat");
    heat.appendChild(span("su-stat-label", "Last 30 days"));
    const days = div("su-days");
    days.setAttribute("role", "img");
    const total = past.perDay.reduce((n, c) => n + c, 0);
    days.setAttribute(
      "aria-label",
      `Sessions per day over the last 30 days, ${total} in all${past.busiest ? `, busiest ${past.busiest.date} with ${past.busiest.count}` : ""}`,
    );
    const max = Math.max(...past.perDay);
    past.perDay.forEach((n, i) => {
      const day = span(`su-day su-day-${level(n, max)}${i === 29 ? " su-today" : ""}`, "");
      const ago = 29 - i;
      day.title = `${n} ${n === 1 ? "session" : "sessions"}, ${ago === 0 ? "today" : ago === 1 ? "1 day ago" : `${ago} days ago`}`;
      days.appendChild(day);
    });
    heat.appendChild(days);
    block.appendChild(heat);
  }
  block.appendChild(span("su-note", "History is kept on this machine."));
  return block;
}

const drawn = new WeakMap();

// Draws the panel into `host`; answers the next reset still ahead (unix
// seconds) so the caller can repaint then, null when none. `onRange` hears
// a press on the 7d, 30d or All control.
export function drawStartUsage(host, rows, { on = true, now = Date.now() / 1000, range = "30", view = "overview", onRange = null, onView = null } = {}) {
  const groups = on ? usageGroups(rows, now) : [];
  const past = on ? history(rows, now, range) : null;
  const last = on ? lastSession(rows, now) : null;
  host.hidden = !groups.length && !past && !last;
  if (host.hidden) {
    drawn.delete(host);
    host.replaceChildren();
    return null;
  }
  // The same view as already on screen is left alone, so a press in the
  // panel keeps its focus while other sessions change around it.
  const shown = JSON.stringify([groups, past, last && [last.tokens, last.cost_usd], range, view]);
  if (drawn.get(host) === shown) return nextReset(rows, now);
  drawn.set(host, shown);
  const active = host.contains?.(globalThis.document?.activeElement) ? globalThis.document.activeElement : null;
  const focused = active?.dataset?.range ? `.su-range-button[data-range="${active.dataset.range}"]` : active?.dataset?.view ? `.su-view-button[data-view="${active.dataset.view}"]` : null;
  host.replaceChildren();

  for (const g of groups) {
    const group = div("su-group");
    const name = document.createElement("h2");
    name.className = "su-provider";
    name.textContent = g.provider;
    group.appendChild(name);
    for (const w of g.windows) {
      const row = div("su-row");
      const bar = span(w.width == null ? "su-bar-none" : "su-bar", "");
      if (w.width != null) {
        const fill = span(`su-fill${w.level === "ok" ? "" : ` su-${w.level}`}`, "");
        fill.style.width = `${w.width}%`;
        bar.appendChild(fill);
      }
      row.append(span("su-window", w.window), bar, span(w.word ? "su-pct su-word" : "su-pct", w.label), span("su-reset", w.reset));
      group.appendChild(row);
    }
    host.appendChild(group);
  }
  if (past) host.appendChild(drawHistory(past, { range, view, onRange, onView }));
  if (last) {
    const total = div("su-totals");
    total.appendChild(span("su-total su-total-label", "Last session"));
    total.appendChild(span("su-total", `${last.tokens.toLocaleString("en-US")} tokens`));
    if (typeof last.cost_usd === "number") total.appendChild(span("su-total", `$${last.cost_usd.toFixed(4)}`));
    host.appendChild(total);
  }
  if (focused) host.querySelector(focused)?.focus?.();
  return nextReset(rows, now);
}

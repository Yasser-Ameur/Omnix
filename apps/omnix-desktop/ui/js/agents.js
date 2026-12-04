// Worktrees and goals (docs/omnix.md 4.19):
// what a worktree session and a child agent in one look like. The header's
// Apply to <base> button, a child card's branch, files and answer state,
// the transcript's best of N line and compare card, the sidebar's branch
// glyph and the project a worktree session belongs to. Every value comes
// from a row or a log item; nothing is drawn from the composer.

import { applyWorktree } from "./api.js";
import { buildMenu, placeMenu } from "./menu.js";

// A worktree session's own folder is under `<repo>/.omnix/worktrees/<id>`:
// it belongs to the project its worktree came from, the same subfolder of
// the main checkout, so the sidebar lists it there.
export function projectCwd(row) {
  const w = row?.worktree;
  const cwd = row?.cwd ?? null;
  if (!w?.path || !w?.repo || !cwd) return cwd;
  const norm = (p) => String(p).replace(/[\\/]+$/, "");
  const path = norm(w.path);
  if (!cwd.startsWith(path)) return cwd;
  const rest = cwd.slice(path.length);
  return norm(w.repo) + rest;
}

// The sidebar's mark on a worktree session's row: a branch glyph whose
// title names the branch and whether it was applied.
export function branchGlyph(row) {
  const w = row?.worktree;
  if (!w?.branch) return null;
  const el = document.createElement("span");
  el.className = "worktree-glyph";
  el.textContent = "⎇";
  el.setAttribute("aria-hidden", "true");
  el.title = w.applied ? `${w.branch}, applied to ${w.base}` : `${w.branch}, from ${w.base}`;
  return el;
}

// The three ways to apply, in the menu's order.
const MODES = [
  { mode: "merge", label: "Merge into {base}" },
  { mode: "squash", label: "Squash into {base}" },
  { mode: "patch", label: "Apply as uncommitted changes" },
];

// What an apply's refusal says, from the server's own sentence.
function refusalText(err) {
  return err?.reason ?? String(err?.message ?? err);
}

// The header's `Apply to <base>` control for a worktree session: a button
// opening Merge, Squash and Apply as changes; `Applied to <base>` once the
// row's `applied` is set; hidden for any other session. `flash(text,
// {error})` says what happened.
export class ApplyButton {
  constructor({ flash } = {}) {
    this.flash = flash ?? (() => {});
    this.el = document.createElement("span");
    this.el.className = "apply-wrap";
    this.el.hidden = true;
    this.button = document.createElement("button");
    this.button.type = "button";
    this.button.className = "apply-button";
    this.button.setAttribute("aria-haspopup", "menu");
    this.button.addEventListener("click", () => this.toggleMenu());
    this.el.appendChild(this.button);
    this.row = null;
    this.busy = false;
    this.menu = null;
    this.onOutside = (e) => {
      if (this.menu && !this.el.contains(e.target) && !this.menu.contains(e.target)) this.closeMenu();
    };
  }

  update(row) {
    this.row = row ?? null;
    const w = row?.worktree;
    this.el.hidden = !w?.branch;
    if (!w?.branch) {
      this.closeMenu();
      return;
    }
    const running = !!(row.running || row.awaiting);
    this.button.textContent = this.busy ? "Applying…" : w.applied ? `Applied to ${w.base}` : `Apply to ${w.base}`;
    this.button.classList.toggle("is-applied", !!w.applied);
    this.button.setAttribute("aria-disabled", String(running || this.busy));
    this.button.title = running
      ? "Unavailable while a turn is running"
      : w.applied
        ? `${w.branch} was applied to ${w.base}; new work can be applied again`
        : `Bring ${w.branch} onto ${w.base}`;
  }

  toggleMenu() {
    if (this.menu) {
      this.closeMenu();
      return;
    }
    if (!this.row?.worktree || this.button.getAttribute("aria-disabled") === "true") return;
    const base = this.row.worktree.base;
    const id = this.row.id;
    const items = MODES.map(({ mode, label }) => ({
      label: label.replace("{base}", base),
      run: () => this.apply(id, mode),
    }));
    this.menu = buildMenu(items, {
      label: `Apply to ${base}`,
      close: () => this.closeMenu(),
    });
    this.menu.style.position = "fixed";
    document.body.appendChild(this.menu);
    this.button.setAttribute("aria-expanded", "true");
    placeMenu(this.menu, { button: this.button });
    setTimeout(() => document.addEventListener("mousedown", this.onOutside), 0);
  }

  closeMenu() {
    if (!this.menu) return;
    this.menu.remove();
    this.menu = null;
    this.button.setAttribute("aria-expanded", "false");
    document.removeEventListener("mousedown", this.onOutside);
  }

  async apply(id, mode) {
    this.closeMenu();
    this.busy = true;
    this.update(this.row);
    try {
      const out = await applyWorktree(id, mode);
      const n = out?.files?.length ?? 0;
      this.flash(`Applied ${out.branch} to ${out.base}: ${n} ${n === 1 ? "file" : "files"}`);
    } catch (err) {
      this.flash(`Could not apply: ${refusalText(err)}`, { error: true });
    } finally {
      this.busy = false;
      this.update(this.row);
    }
  }
}

// What each child's latest result said, by child id, read off the parent's
// transcript as it draws a spawn, `agent_wait` or `agent_done` result: its
// changed files and whether its answer met its schema.
const childResults = new Map();
const listeners = new Set();

export function onChildResults(fn) {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

// A tool result's content as an object, or null.
function contentOf(content) {
  if (content && typeof content === "object") return content;
  try {
    const v = JSON.parse(String(content ?? ""));
    return v && typeof v === "object" ? v : null;
  } catch {
    return null;
  }
}

// Notes what a spawn, `agent_wait`, `agent_done` or a batch result said
// about each child. Called by the transcript for every tool result.
export function noteChildResult(data) {
  const content = contentOf(data?.content);
  if (!content) return;
  const rows = Array.isArray(content.tasks) ? content.tasks : [content];
  let changed = false;
  for (const r of rows) {
    if (typeof r?.child_id !== "string") continue;
    const before = JSON.stringify(childResults.get(r.child_id) ?? null);
    const next = {
      files: Array.isArray(r.changed_files) ? r.changed_files.length : null,
      checked: r.output !== undefined && r.output !== null,
      failed: typeof r.error === "string" && r.error.includes("output_schema"),
    };
    if (JSON.stringify(next) !== before) {
      childResults.set(r.child_id, next);
      changed = true;
    }
  }
  if (changed) for (const fn of listeners) fn();
}

// The part of a card's signature this module draws.
export function childSignature(row) {
  return JSON.stringify([row?.worktree?.branch ?? null, row?.worktree?.applied ?? null, childResults.get(row?.id) ?? null]);
}

// A child card's extra lines: its branch and changed files' count for a
// child in a worktree, with Apply once it ended (Applied after), and the
// answer's schema state. Null when there is nothing to say.
export function childCardExtras(row, { flash } = {}) {
  const w = row?.worktree;
  const result = childResults.get(row?.id);
  if (!w?.branch && !result?.checked && !result?.failed) return null;
  const box = document.createElement("div");
  box.className = "bg-card-extras";
  if (w?.branch) {
    const line = document.createElement("div");
    line.className = "bg-card-branch";
    const files = result?.files;
    line.textContent = files == null ? w.branch : `${w.branch} · ${files} ${files === 1 ? "file" : "files"} changed`;
    box.appendChild(line);
    const ended = !row.running && !row.awaiting && !!row.ended_at;
    if (ended) {
      const apply = new ApplyButton({ flash });
      apply.button.classList.add("bg-card-apply");
      apply.update(row);
      box.appendChild(apply.el);
    }
  }
  if (result?.checked || result?.failed) {
    const answer = document.createElement("div");
    answer.className = result.failed ? "bg-card-answer is-error" : "bg-card-answer";
    answer.textContent = result.failed ? "Answer failed its schema" : "Answer checked";
    box.appendChild(answer);
  }
  return box;
}

// A batch's tally, `3 agents: 2 answered, 1 failed`, or null for any
// other result.
export function batchSummary(content) {
  const c = contentOf(content);
  if (!Array.isArray(c?.tasks)) return null;
  const failed = c.tasks.filter((t) => typeof t?.error === "string").length;
  const n = c.tasks.length;
  return `${n} ${n === 1 ? "agent" : "agents"}: ${n - failed} answered, ${failed} failed`;
}

// A `best_of` item's line: `Best of 3 running: m1, m2, run 3`, each name a
// link to its session.
export function bestOfLine(data) {
  const el = document.createElement("div");
  el.className = "line notice best-of-line";
  const runs = Array.isArray(data?.runs) ? data.runs : [];
  el.append(`Best of ${runs.length} running: `);
  runs.forEach((r, i) => {
    if (i) el.append(", ");
    el.appendChild(sessionLink(r?.id, typeof r?.model === "string" ? r.model : `run ${i + 1}`));
  });
  return el;
}

function sessionLink(id, text) {
  const link = document.createElement("button");
  link.type = "button";
  link.className = "notice-link";
  link.textContent = text;
  link.addEventListener("click", () =>
    link.dispatchEvent(new CustomEvent("omnix:open-session", { bubbles: true, detail: { id } })),
  );
  return link;
}

// How a compare card finds a run's current row (app.js sets it to the
// sidebar's rows), and the cards drawn, which `refreshCompareCards` brings
// up to date as rows change.
let rowLookup = () => null;
const liveCards = new Set();

export function setRowLookup(fn) {
  rowLookup = fn;
}

export function refreshCompareCards() {
  for (const card of liveCards) {
    if (!card.isConnected) {
      liveCards.delete(card);
      continue;
    }
    card.refresh();
  }
}

// How many changed files a compare row names before its expand button.
const FILES_SHOWN = 3;

// A run's changed files: the first few named inline, the rest behind one
// button that shows them all, so every name is reachable by touch and by
// keyboard, never only in a hover tooltip.
function changedFilesLine(names) {
  const line = document.createElement("div");
  line.className = "compare-files";
  if (!names.length) {
    line.hidden = true;
    return line;
  }
  const text = document.createElement("span");
  text.className = "compare-file-names";
  const few = names.slice(0, FILES_SHOWN).join(", ");
  text.textContent = few;
  line.appendChild(text);
  const rest = names.length - FILES_SHOWN;
  if (rest > 0) {
    const more = document.createElement("button");
    more.type = "button";
    more.className = "compare-more";
    more.setAttribute("aria-expanded", "false");
    more.textContent = `and ${rest} more`;
    more.addEventListener("click", () => {
      const open = more.getAttribute("aria-expanded") !== "true";
      more.setAttribute("aria-expanded", String(open));
      text.textContent = open ? names.join(", ") : few;
      more.textContent = open ? "Show fewer" : `and ${rest} more`;
    });
    line.appendChild(more);
  }
  return line;
}

// A run's cost as the card reads it.
function costText(cost) {
  return typeof cost === "number" ? `$${cost.toFixed(2)}` : "plan";
}

// A `best_of.result` item's compare card: one row per run with its model,
// branch, changed files, size, cost and summary, and Apply. `rowOf(id)`
// gives a run's current row, so a row reads Applied once its worktree was
// applied; `flash` says what an apply did.
export function compareCard(data, { rowOf = (id) => rowLookup(id), flash } = {}) {
  const card = document.createElement("div");
  card.className = "line compare-card";
  const head = document.createElement("div");
  head.className = "compare-head";
  const runs = Array.isArray(data?.runs) ? data.runs : [];
  head.textContent = `Best of ${runs.length} compared`;
  card.appendChild(head);
  const list = document.createElement("div");
  list.className = "compare-rows";
  list.setAttribute("role", "list");
  const buttons = [];
  for (const r of runs) {
    const row = document.createElement("div");
    row.className = "compare-row";
    row.setAttribute("role", "listitem");
    const top = document.createElement("div");
    top.className = "compare-row-top";
    const model = sessionLink(r?.id, typeof r?.model === "string" ? r.model : "route");
    model.classList.add("compare-model");
    const branch = document.createElement("span");
    branch.className = "compare-branch";
    branch.textContent = typeof r?.branch === "string" ? r.branch : "no worktree";
    top.append(model, branch);
    const facts = document.createElement("div");
    facts.className = "compare-facts";
    const names = Array.isArray(r?.changed_files)
      ? r.changed_files.filter((f) => typeof f === "string")
      : [];
    const files = names.length;
    const filesEl = document.createElement("span");
    filesEl.textContent = `${files} ${files === 1 ? "file" : "files"}`;
    const add = document.createElement("span");
    add.className = "compare-add";
    add.textContent = `+${Number(r?.added) || 0}`;
    const del = document.createElement("span");
    del.className = "compare-del";
    del.textContent = `-${Number(r?.removed) || 0}`;
    const cost = document.createElement("span");
    cost.textContent = costText(r?.cost_usd);
    facts.append(filesEl, add, del, cost);
    const summary = document.createElement("div");
    summary.className = "compare-summary";
    summary.textContent = typeof r?.summary === "string" ? r.summary : "No reply";
    const apply = new ApplyButton({ flash });
    apply.button.classList.add("compare-apply");
    const live = rowOf(r?.id);
    apply.update(live ?? { id: r?.id, worktree: { branch: r?.branch, base: "its base" } });
    buttons.push({ id: r?.id, apply });
    row.append(top, facts, changedFilesLine(names), summary, apply.el);
    list.appendChild(row);
  }
  card.appendChild(list);
  // The rows' Apply follow the runs' rows as they change.
  card.refresh = () => {
    for (const { id, apply } of buttons) {
      const live = rowOf(id);
      if (live) apply.update(live);
    }
  };
  liveCards.add(card);
  return card;
}

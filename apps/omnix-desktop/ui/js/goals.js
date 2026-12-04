// Worktrees and goals (docs/omnix.md 4.19):
// the goal bar above the composer (the row's `goal`: its text, the round
// and Stop while active, one quiet line saying how it ended), the loops
// strip under it (`GET /sessions/{id}/loops`, each with its next run and
// Stop), the composer's `/goal`, `/loop`, `/best-of` and `/apply`, and the
// quiet `Goal` or `Loop` label above a turn either started.

import { addLoop, applyWorktree, bestOf, deleteLoop, listLoops, setGoal, stopGoal } from "./api.js";

// `/loop`'s interval: `90s`, `5m`, `1h`, or bare seconds.
export function parseInterval(text) {
  const m = /^(\d+)([smh]?)$/.exec(String(text ?? "").trim());
  if (!m) return null;
  const n = Number(m[1]);
  return m[2] === "h" ? n * 3600 : m[2] === "m" ? n * 60 : n;
}

// An interval in words: `5 min`, `1 h`, `90 s`.
export function intervalText(secs) {
  if (secs % 3600 === 0) return `${secs / 3600} h`;
  if (secs % 60 === 0) return `${secs / 60} min`;
  return `${secs} s`;
}

// A goal that ended, in one line.
export function goalEndText(goal) {
  const round = Number(goal?.round) || 0;
  switch (goal?.state) {
    case "met":
      return `Goal met in ${round} ${round === 1 ? "round" : "rounds"}`;
    case "rounds":
      return `Goal not met: ${goal.reason ?? `after ${round} rounds`}`;
    case "idle":
      return `Goal stopped: ${goal.reason ?? "no activity"}`;
    case "refused":
      return `Goal stopped: ${goal.reason ?? "the model refused"}`;
    case "failed":
      return `Goal failed: ${goal.reason ?? "a round failed"}`;
    case "stopped":
      return `Goal stopped: ${goal.reason ?? "stopped"}`;
    default:
      return "";
  }
}

// The quiet label above a turn the goal or a loop started, or above a
// message a parent agent sent its child (`from: "parent"`),
// or null.
export function turnLabel(data) {
  let text = null;
  if (data?.goal === true) text = "Goal";
  else if (data?.loop === true) text = "Loop";
  else if (data?.from === "parent") text = "From parent";
  else if (data?.system === true) text = "System";
  if (!text) return null;
  const el = document.createElement("div");
  el.className = "turn-label";
  el.textContent = text;
  return el;
}

// The next run of a loop, relative to now, at draw time.
function nextRunText(at) {
  const secs = Math.max(0, Math.round(Number(at) - Date.now() / 1000));
  if (secs < 60) return "next run within a minute";
  if (secs < 3600) return `next run in ${Math.round(secs / 60)} min`;
  return `next run in ${Math.round(secs / 3600)} h`;
}

// The bar and the strip, drawn into `el` (the composer's slot above its
// input). `flash(text, {error})` says what a click did.
export class GoalBar {
  constructor(el, { flash } = {}) {
    this.el = el;
    this.flash = flash ?? (() => {});
    this.id = null;
    this.goal = null;
    this.loops = [];
    // The goal that ended and is still said, until the next turn starts.
    this.endedShown = null;
    this.loopTimer = null;
    this.render();
  }

  // The open session's row: its goal, and a loop list asked again when
  // the session changed or a turn ended.
  update(row) {
    const id = row?.id ?? null;
    const changed = id !== this.id;
    this.id = id;
    const goal = row?.goal ?? null;
    if (changed) this.endedShown = null;
    if (goal && goal.state !== "active") {
      // An ended goal is said once, until the next turn's `user` item.
      const key = JSON.stringify([goal.text, goal.state, goal.round]);
      if (this.goal?.state === "active" || changed) this.endedShown = key;
    }
    // The next turn's start takes an ended goal's line away.
    if (row?.running && goal?.state !== "active" && !changed) this.endedShown = null;
    this.goal = goal;
    if (changed || !row?.running) this.refreshLoops();
    this.render();
  }

  async refreshLoops() {
    const id = this.id;
    if (!id) {
      this.loops = [];
      return;
    }
    try {
      const { loops } = await listLoops(id);
      if (this.id !== id) return;
      this.loops = Array.isArray(loops) ? loops : [];
    } catch {
      if (this.id !== id) return;
      this.loops = [];
    }
    this.render();
  }

  render() {
    this.el.replaceChildren();
    const goal = this.goal;
    if (goal?.state === "active") {
      const bar = document.createElement("div");
      bar.className = "goal-bar";
      bar.setAttribute("role", "status");
      const label = document.createElement("span");
      label.className = "goal-label";
      label.textContent = "Goal";
      const text = document.createElement("span");
      text.className = "goal-text";
      text.textContent = goal.text ?? "";
      text.title = goal.text ?? "";
      const round = document.createElement("span");
      round.className = "goal-round";
      round.textContent = `Round ${goal.round ?? 0} of ${goal.max_rounds ?? 0}`;
      const stop = document.createElement("button");
      stop.type = "button";
      stop.className = "goal-stop";
      stop.textContent = "Stop";
      stop.setAttribute("aria-label", "Stop the goal");
      stop.addEventListener("click", () => this.stopGoal());
      bar.append(label, text, round, stop);
      this.el.appendChild(bar);
    } else if (goal && this.endedShown) {
      const line = document.createElement("div");
      line.className = goal.state === "met" ? "goal-ended" : "goal-ended is-quiet";
      line.textContent = goalEndText(goal);
      this.el.appendChild(line);
    }
    for (const l of this.loops) {
      const strip = document.createElement("div");
      strip.className = l.state === "active" ? "loop-strip" : "loop-strip is-ended";
      const label = document.createElement("span");
      label.className = "loop-label";
      label.textContent = `Every ${intervalText(Number(l.interval_secs) || 0)}`;
      const prompt = document.createElement("span");
      prompt.className = "loop-prompt";
      prompt.textContent = l.prompt ?? "";
      prompt.title = l.prompt ?? "";
      const when = document.createElement("span");
      when.className = "loop-when";
      when.textContent = l.state === "active" ? nextRunText(l.next_at) : (l.reason ?? "ended");
      const stop = document.createElement("button");
      stop.type = "button";
      stop.className = "loop-stop";
      stop.textContent = l.state === "active" ? "Stop" : "Remove";
      stop.setAttribute("aria-label", `${stop.textContent} the loop ${l.prompt ?? ""}`);
      stop.addEventListener("click", () => this.stopLoop(l.id));
      strip.append(label, prompt, when, stop);
      this.el.appendChild(strip);
    }
    this.el.hidden = !this.el.firstChild;
    // The strip's relative time is drawn again each minute it shows.
    clearTimeout(this.loopTimer);
    if (this.loops.some((l) => l.state === "active")) {
      this.loopTimer = setTimeout(() => this.render(), 30_000);
    }
  }

  async stopGoal() {
    if (!this.id) return;
    try {
      const { goal } = await stopGoal(this.id);
      this.goal = goal;
      this.endedShown = JSON.stringify([goal.text, goal.state, goal.round]);
      this.render();
    } catch (err) {
      this.flash(`Could not stop the goal: ${err?.reason ?? err}`, { error: true });
    }
  }

  async stopLoop(loopId) {
    const id = this.id;
    if (!id) return;
    try {
      await deleteLoop(id, loopId);
    } catch (err) {
      this.flash(`Could not stop the loop: ${err?.reason ?? err}`, { error: true });
    }
    await this.refreshLoops();
  }
}

// The composer's `/goal`, `/loop`, `/best-of` and `/apply` for session
// `id`: runs it and answers the line to say, or throws the server's
// reason.
export async function runTrackCommand(name, args, id) {
  if (!id) throw new Error("no session is open");
  const words = String(args ?? "").trim().split(/\s+/).filter(Boolean);
  switch (name) {
    case "goal": {
      if (words.length === 0) throw new Error("/goal <text> sets a goal; /goal stop stops it");
      if (words.length === 1 && words[0] === "stop") {
        const { goal } = await stopGoal(id);
        return goalEndText(goal);
      }
      const { goal } = await setGoal(id, args.trim());
      return `Goal set: round ${goal.round} of ${goal.max_rounds}`;
    }
    case "loop": {
      const secs = parseInterval(words[0]);
      const prompt = words.slice(1).join(" ");
      if (secs == null || !prompt) throw new Error("/loop <interval> <prompt>, the interval as 90s, 5m, 1h or seconds");
      const { loop } = await addLoop(id, secs, prompt);
      return `Loop added: every ${intervalText(loop.interval_secs)}`;
    }
    case "best-of": {
      const n = words[0] ? Number(words[0]) : null;
      if (words[0] && !Number.isInteger(n)) throw new Error("/best-of [n]: n runs of the last message, 2 to 6");
      const { runs } = await bestOf(id, n);
      return `Best of ${runs.length} started`;
    }
    case "apply": {
      const mode = ["merge", "squash", "patch"].find((m) => words.includes(m)) ?? null;
      const out = await applyWorktree(id, mode);
      return `Applied ${out.branch} to ${out.base}`;
    }
    default:
      throw new Error(`/${name} is not a command`);
  }
}

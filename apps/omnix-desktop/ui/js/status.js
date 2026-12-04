// Tracks the state a turn is in and hands two things out as plain
// data, no DOM of its own: the context usage ring's `CustomEvent`
// (`emitContextUsage`, composer.js's own listener) and its `costLabel()`, read
// directly by whatever needs the cost string.
//
// The state this module tracks: model and provider from the last `route`
// event, cost from `usage` (never repriced here, the server's own number),
// and the state glyph, the same fields `apps/omnix/src/tui/status.rs` shows.
//
// `cost_usd` is one `usage` item per turn
// (docs/omnix.md 4.10), so a session's own cost is the sum of
// every turn's, not just the last one; a route whose provider is
// `claude_code` or `codex` prices nothing (its own `usage` always carries
// `cost_usd: null`, `billing: "plan"`), so the line reads "plan" there
// instead of a dollar amount that would only ever read "$?".
//
// With no route, `provider`/`model` are
// both `null`. Writing `?/?` next to the `$?` cost
// fallback and (while parked) the wait glyph would read as three question
// marks in a row, so no route reads "no route yet" once instead of
// `?/?`, and a parked turn keeps whatever model last spoke but replaces the
// cost slot with "awaiting your decision", the wait glyph carrying the
// state, not a repeated `?`.
//
// This module also carries the one place both halves of
// the composer's context ring live, `route`'s own `context_window` and the
// latest `usage`'s `input` (the same pair popovers.js's usage popover reads
// off a session's full log on demand). Rather than duplicate that reasoning
// in composer.js, or have app.js pass a third
// value through every event handler, this fires a `CustomEvent` on every
// `apply` the same way the composer's own background tasks chip already
// listens for one from rightcol.js, so app.js needs no change: it already
// calls `status.apply(type, data)` for every item of the active session.

import { errorShape } from "./items.js";

export class StatusLine {
  constructor() {
    this.provider = null;
    this.model = null;
    this.costUsd = null;
    this.state = "idle";
    this.contextWindow = null;
    this.lastInputTokens = null;
  }

  // Back to the blank line, for a session switch: the status line states
  // which model spoke and what it cost for this session, never the last
  // one's (DESIGN.md Voice, rule 1).
  reset() {
    this.provider = null;
    this.model = null;
    this.costUsd = null;
    this.state = "idle";
    this.contextWindow = null;
    this.lastInputTokens = null;
    this.emitContextUsage();
  }

  apply(type, data) {
    switch (type) {
      case "route":
        this.provider = data.provider;
        this.model = data.model;
        if (typeof data.context_window === "number") this.contextWindow = data.context_window;
        break;
      case "usage":
        if (data.cost_usd != null) this.costUsd = (this.costUsd ?? 0) + data.cost_usd;
        if (typeof data.input === "number") this.lastInputTokens = data.input;
        break;
      case "reasoning":
        this.state = "thinking";
        break;
      case "text.delta":
        if (this.state !== "tool") this.state = "thinking";
        break;
      case "tool.call":
        this.state = "tool";
        break;
      case "tool.result":
        // A result a fork wrote starts no turn and settles the fork to idle:
        // it follows the marker, a background child's own agent_done call
        // included.
        this.state = data.forked ? "idle" : "thinking";
        break;
      case "fork":
        // A fork is idle whatever its copy ended on (a parked approval, a
        // call the cut left open) until its own first turn starts. Its cost
        // counts only its own usage, as its row's does: the source paid for
        // the copy. The context reading keeps the copied input tokens: the
        // fork's context is the copy.
        this.state = "idle";
        this.costUsd = null;
        break;
      case "approval.needed":
        this.state = "waiting";
        break;
      case "decision":
        // Answered: the parked call runs now (an allow) or the model reads
        // the denial; either way the turn is moving again.
        this.state = "tool";
        break;
      case "turn.done":
        this.state = "done";
        break;
      case "error":
        // A hook's own line is a notice, never a failed turn; so are a
        // refused settings file and a background notice.
        if (errorShape(data) === "error") this.state = "error";
        break;
      default:
        break;
    }
    // The ring's tooltip carries the state word, so every item that can change
    // `this.state` (not just `route`/`usage`, which only ever change the
    // pct) has to refresh it too, or the tooltip would read "thinking"
    // through an entire `done` or `waiting` turn.
    this.emitContextUsage();
  }

  // `{pct, known, cost, state}`, composer.js's ring: `known` is true only once both a context window and at least one turn's
  // input tokens have arrived for the active session, so a route with no
  // context window and a fresh session with no usage yet both read as
  // unknown rather than a misleading 0%. `cost` and `state` show in the
  // ring's own tooltip (`composer.js`'s `setContextUsage`), the cost built
  // with this module's `costLabel`.
  emitContextUsage() {
    const known = typeof this.contextWindow === "number" && typeof this.lastInputTokens === "number" && this.contextWindow > 0;
    const pct = known ? Math.round((this.lastInputTokens / this.contextWindow) * 100) : 0;
    document.dispatchEvent(
      new CustomEvent("omnix:context-usage", { detail: { pct, known, cost: this.costLabel(), state: this.state } }),
    );
  }

  // The cost slot's own label, read by `emitContextUsage` for the ring's
  // tooltip (composer.js's `setContextUsage`).
  costLabel() {
    const isPlan = this.provider === "claude_code" || this.provider === "codex";
    if (this.state === "waiting") return "awaiting your decision";
    if (isPlan) return "plan";
    return this.costUsd != null ? `$${this.costUsd.toFixed(4)}` : "$?";
  }
}

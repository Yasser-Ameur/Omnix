// The same event to line model as `apps/omnix/src/tui/transcript.rs`: text
// deltas join into one streaming paragraph until a tool call, tool result or
// turn end finishes it, a tool call or result starts folded, reasoning shows
// one "thinking" marker while it lasts.
//
// Elapsed time: the log carries no timestamps
// (`crates/omnix/src/log.rs` writes only `{item, data}`), so a tool row's
// elapsed time and a turn's own "Worked for" total are both measured client
// side, `Date.now()` at the moment `tool.call`/`tool.result` and the turn's
// first `user` item are applied here. That degrades gracefully for a
// replayed session (its items arrive back to back, so a re-opened session
// shows ~0s), which is accepted: a time measured client side from arrival.

import {
  changeTitle,
  codexChangeRows,
  countsKnown,
  kindTag,
  delegatedEditRow,
  diffBody,
  diffStatChip,
  fileKey,
  fileTitle,
  mergeRowsByPath,
  renderInlineDiff,
  patchFileRows,
  relativePath,
} from "./diff.js";
import { attachmentUrl } from "./api.js";
import {
  commandText,
  execNote,
  execOutcome,
  isExecTool,
  renderCommandBlock,
  renderExecOutput,
  toolDisplayName,
  TRUNCATION_BANNER,
} from "./exec.js";
import { attachPluginItems, forgetPluginItems, lastTranscriptLine, noteChatUser, pluginRenderer, transcriptAppend } from "./plugins.js";
import { UndoCards } from "./undo.js";
import { batchSummary, bestOfLine, compareCard, noteChildResult } from "./agents.js";
import { turnLabel } from "./goals.js";
import { flash } from "./notice.js";
import {
  CRASH_NOTICE,
  RESET_NOTICE,
  agentResultSummary,
  agentToolChild,
  agentToolHeading,
  appendLive,
  errorLines,
  errorShape,
  hookRowText,
  monitorText,
  shellFields,
  trustDecidedText,
} from "./items.js";

export class Transcript {
  // `onFilesChanged(totals)`, optional, fires with this session's running
  // `{files, added, removed}` tally whenever a "files changed" card is
  // pushed, so the thread header's diff stat can read it without
  // this module knowing anything about the header.
  constructor(container, onFilesChanged) {
    // Each call's card by its id, kept past its result so
    // a background job's `tool.delta` still finds it, and each card's live
    // output box (`{el, text}`) while it shows.
    this.cardsById = new Map();
    this.liveOutput = new Map();
    this.agentDoneIds = new Set();
    this.lastAgentDone = null;
    this.container = container;
    this.onFilesChanged = onFilesChanged ?? (() => {});
    this.lines = []; // {kind, ...} rendered elements, in order
    this.clearPartial();
    // Spec section 4: a link inside assistant prose opens through the
    // Tauri shell, never in-webview (`popovers.js`'s own "Get help" row
    // notes this app registers no opener plugin, so a real system open is
    // attempted first and a new-tab fallback used when it is unavailable,
    // same choice, one delegated listener instead of one per link).
    this.container.addEventListener("click", (e) => {
      const a = e.target.closest?.("a[data-href]");
      if (a) {
        e.preventDefault();
        openExternalLink(a.dataset.href);
      }
    });
    // apply_patch calls this turn, id -> input, resolved into a "files
    // changed" card's rows once their tool.result lands (a turn's files
    // changed card is built from that turn's apply_patch tool results).
    this.pendingPatches = new Map();
    this.turnPatches = [];
    // The turn id and files of the last `checkpoint.files` item,
    // whose changed files card offers Undo; kept across a chained steer's
    // `turn.done`, cleared by the next turn's own `user` item. `turnRows`
    // keeps each such turn's patch rows, which an `undo` takes out of the
    // running totals and the diff pane and a `redo` puts back.
    this.checkpointTurn = null;
    this.checkpointFiles = [];
    this.turnRows = new Map();
    this.undoCards = new UndoCards(() => this.sessionId);
    this.totals = { files: 0, added: 0, removed: 0 };
    // Every files changed row this session wrote, in call order: the diff
    // pane's file list is these merged one per file
    // (`getFilesChanged`), as a files changed card merges its turn's, so a
    // file edited twice reads the same counts and diff in both.
    this.sessionRows = [];
    // The rows of undone turns, which `getFilesChanged` leaves
    // out until a redo puts them back.
    this.undoneRows = new Set();
    // tool_call id -> {statusEl, startedAt, parkedAt, parkedMs, tickHandle}
    // (the elapsed time and the parked
    // span): `statusEl` is the row's own live status text, ticking once a
    // second while the call runs, reading "waiting on you" for the span
    // between `approval.needed` and its `decision` instead of a running
    // count, and excluded (`parkedMs`) from the final elapsed the matching
    // `tool.result` shows.
    this.pendingToolCalls = new Map();
    // Keys a streak record for a call with no id, `call:N`, never reused,
    // so two id-less calls never share a record.
    this.idlessCalls = 0;
    // The session's own cwd, set once by the
    // caller (`setCwd`) before or as items arrive: every path a row or card
    // shows reads relative to it, the absolute kept in a title attribute.
    this.cwd = null;
    // Date.now() at the last `user` item, the turn's own start time for the
    // "Worked for" divider; the divider needs both `turn.done` and
    // a `usage` item, which can arrive in either order, so each is stashed
    // until the other shows up.
    this.turnStartedAt = null;
    this.turnTs = null;
    this.turnDonePending = false;
    this.pendingUsage = null;
    // The last session's silence line went with its lines: the next
    // session's first item must not splice one of its own away.
    this.stalledLine = null;
    // A plain `error` already shown this turn, so a `turn.done` with stop
    // reason `error` does not say it twice.
    this.turnErrorShown = false;
    // The feedback row: once per session, the first `turn.done` after the
    // first completed turn, never on every turn (a row after every
    // turn would train people to dismiss it, and waiting for a third
    // completed turn would read as "the row never shows
    // up" for a short session). `completedTurns` counts turns this session
    // has finished; `feedbackShown` latches once the row has been pushed so
    // a second, third, ... turn.done never pushes another one. The
    // localStorage key still carries `sessionId` (each session records its own
    // answer, not a shared one).
    this.sessionId = null;
    this.completedTurns = 0;
    this.feedbackShown = false;
    // A delegated `tool.call` named `Agent`
    // opens a group; every row that follows joins it, by position, until the
    // matching `tool.result` closes it (a stack so a nested `Agent` call
    // inside one group opens a group of its own, positionally inside the
    // first). `agentGroups` is id -> the group's own render state; a row
    // carrying an `agent` field (a parent id the server may add later) joins
    // that group directly instead of whatever the stack says.
    this.agentGroups = new Map();
    this.agentGroupStack = [];
    // A bridged tool (`spawn_agent`, and `run_command`
    // in the current writer) reaches the log twice for one call:
    // `mcp__omnix__<name>` (the claude_code CLI's own delegated report) and
    // `<name>` (Omnix's own log of the op the bridge then ran, under its own
    // id), normalized to the same display name by `normalizeToolName`. The
    // second one to arrive, while the first is still unresolved (no
    // `tool.result` yet) and its input matches, is folded onto the first
    // row's own call id instead of pushing a second row. `openTwins` holds
    // `{id, name, input, matched}` for every still-open one, since the CLI
    // batches several calls in one message before the bridge runs any; an
    // entry leaves once its result lands.
    this.openTwins = [];
    // aliasId -> primaryId, and the set of primary ids whose one merged
    // result row has already been rendered, so the twin's own `tool.result`
    // (if the server ever sends one for each id) is dropped rather than
    // opening a second result row under the merged call row.
    this.twinAliases = new Map();
    this.twinResolvedPrimary = new Set();
    // Delegated CLI steps carry a small CLI
    // mark or the provider mark: the current turn's own route (provider,
    // model), set on every `route` item so a later delegated tool row can
    // show the vendor's mark instead of a bare "CLI" badge.
    this.currentRoute = null;
    // The name and input a still open
    // `approval.needed` carried, keyed by `tool_call_id`, so the matching
    // `decision` item can still name the tool's own path chip once it lands
    // (the `decision` item itself carries no `input`), and an
    // entry still here when its call closes or its turn ends was never
    // answered, which draws the "Cancelled" line.
    this.pendingApprovalInputs = new Map();
    // An `auto.decision` ask's reason by call id, until
    // the `approval.needed` it precedes takes it to the approval card.
    this.autoAsks = new Map();
    // A run of top
    // level (ungrouped) tool-call cards folds under one "Ran N commands...
    // ›" line as soon as the streak starts (every streak of one call or
    // more, not just past six); `activityWrapper` is the current streak,
    // its fold's own DOM and its calls (`ensureActivityWrapper`). Any other
    // kind of line (a paragraph, a thinking marker, a user turn, a divider,
    // an agent group) ends the streak, since folding across one would hide
    // more than "several finished background actions".
    this.activityWrapper = null;
    this.resetConsecutive();
    // Whether the viewport was already
    // pinned to the newest line before this push, so a user who scrolled up
    // to reread something is not yanked back down by the next event.
    this.pinnedToBottom = true;
    // A scroll this code caused must not be read as the user scrolling
    // up: two reflows inside one scroll event's latency once left the
    // handler reading a 40 px gap from the first reflow and unpinning.
    this.ownScrolls = 0;
    this.container.addEventListener("scroll", () => {
      if (this.ownScrolls > 0) {
        this.ownScrolls -= 1;
        this.updateJumpPill();
        return;
      }
      const { scrollTop, scrollHeight, clientHeight } = this.container;
      this.pinnedToBottom = scrollHeight - (scrollTop + clientHeight) < 24;
      this.updateJumpPill();
    });
    // A layout change (the column opening, a window resize) reflows the
    // transcript without pushing an item; a pinned viewport follows the
    // newest line through it, as the Claude Code and Codex desktop apps do.
    if (typeof ResizeObserver === "function") {
      const observer = new ResizeObserver(() => {
        if (this.pinnedToBottom) this.scrollToEndNow();
        this.updateJumpPill();
      });
      observer.observe(this.container);
    }
    // A "jump to latest" pill once the user has scrolled away from
    // the bottom. `position: fixed`, its own position recomputed off the
    // transcript's own bounding rect (rather than relying on #main having
    // `position: relative`), so it floats
    // over the transcript's own bottom edge with no dependency on shell
    // markup.
    this.jumpPill = document.createElement("button");
    this.jumpPill.type = "button";
    this.jumpPill.className = "jump-to-latest";
    this.jumpPill.textContent = "Jump to latest ↓";
    this.jumpPill.hidden = true;
    this.jumpPill.addEventListener("click", () => {
      this.pinnedToBottom = true;
      this.scrollToEndNow();
      this.updateJumpPill();
    });
    document.body.appendChild(this.jumpPill);
    document.addEventListener("visibilitychange", () => {
      if (!document.hidden && this.partialDirty) this.schedulePartial();
    });
    if (typeof window !== "undefined") {
      window.addEventListener("resize", () => this.updateJumpPill());
    }
  }

  updateJumpPill() {
    if (!this.jumpPill) return;
    if (this.pinnedToBottom) {
      this.jumpPill.hidden = true;
      return;
    }
    const rect = this.container.getBoundingClientRect();
    if (rect.width === 0 && rect.height === 0) {
      this.jumpPill.hidden = true;
      return;
    }
    this.jumpPill.hidden = false;
    this.jumpPill.style.left = `${rect.left + rect.width / 2}px`;
    this.jumpPill.style.top = `${rect.bottom - 44}px`;
  }

  scrollToEndNow() {
    const c = this.container;
    // The browser clamps scrollTop to scrollHeight minus clientHeight; a
    // credit taken for an assignment it clamped away never fires a scroll
    // event and would swallow the user's next real one.
    const target = Math.max(0, c.scrollHeight - c.clientHeight);
    const before = c.scrollTop;
    if (Math.abs(before - target) < 1) return;
    this.ownScrolls += 1;
    c.scrollTop = target;
    if (c.scrollTop === before) this.ownScrolls -= 1;
  }

  // Clears everything scoped to one session: the rendered lines (the caller
  // still owns wiping the container itself), any in-flight patch or
  // streaming state, and the running diff tally, notifying the header so it
  // does not keep showing the previous session's stat. `sessionId`, when
  // given, keys the feedback row's own localStorage entries.
  resetSession(sessionId = null) {
    // A row a mod logged for the session being left belongs to it alone.
    this.heldRows = [];
    this.shellRunningCard = null;
    this.finishPartial();
    this.lines = [];
    this.earlierLines = [];
    forgetPluginItems();
    this.cardsById = new Map();
    this.liveOutput = new Map();
    this.pendingPatches = new Map();
    this.turnPatches = [];
    this.checkpointTurn = null;
    this.checkpointFiles = [];
    this.turnRows = new Map();
    this.undoCards.clear();
    this.undoCards.setBusy("");
    this.totals = { files: 0, added: 0, removed: 0 };
    this.sessionRows = [];
    this.undoneRows = new Set();
    for (const state of this.pendingToolCalls.values()) {
      if (state.tickHandle) clearInterval(state.tickHandle);
    }
    this.pendingToolCalls = new Map();
    this.openTwins = [];
    this.twinAliases = new Map();
    this.twinResolvedPrimary = new Set();
    this.turnStartedAt = null;
    this.turnTs = null;
    this.turnDonePending = false;
    this.pendingUsage = null;
    // The last session's silence line went with its lines: the next
    // session's first item must not splice one of its own away.
    this.stalledLine = null;
    // A plain `error` already shown this turn, so a `turn.done` with stop
    // reason `error` does not say it twice.
    this.turnErrorShown = false;
    this.sessionId = sessionId;
    this.userTurnCount = 0;
    this.completedTurns = 0;
    this.feedbackShown = false;
    this.pinnedToBottom = true;
    this.updateJumpPill();
    for (const group of this.agentGroups.values()) {
      if (group.tickHandle) clearInterval(group.tickHandle);
    }
    this.agentGroups = new Map();
    this.agentGroupStack = [];
    this.dispatchAgentGroups();
    this.currentRoute = null;
    this.pendingApprovalInputs = new Map();
    this.autoAsks = new Map();
    this.resetConsecutive();
    this.onFilesChanged({ ...this.totals });
  }

  // The diff pane's data source: every file this session has
  // touched, one row per file with every change to it summed and joined,
  // merged the way a "files changed" card merges its turn's rows.
  getFilesChanged() {
    return mergeRowsByPath(
      this.sessionRows.filter((row) => !this.undoneRows.has(row)),
      this.cwd,
    );
  }

  // The session's own cwd, so every path
  // chip built after this call reads relative to it. The caller sets this
  // once a session is selected, alongside `resetSession`.
  setCwd(cwd) {
    this.cwd = cwd ?? null;
  }

  // A resolved `apply_patch`/`Edit`/`Write` result turned into a "files
  // changed" row: `relPath` computed once here, the one place that
  // knows the session's cwd, so every consumer of `getFilesChanged()`
  // (the files changed card, the Review pane) reads it back for free. A
  // delegated Edit's or Write's row (`delegatedEditRow`) comes counted and
  // is kept as it is; a `{path, diff}` input's diff is someone else's
  // text, read through `diffBody` so its headers are dropped and a removed
  // `-- note` still counts.
  patchRow(input) {
    const path = input.path ?? "?";
    const relPath = relativePath(this.cwd, path);
    if (typeof input.added === "number" && typeof input.removed === "number") {
      return { path, relPath, diff: input.diff ?? "", added: input.added, removed: input.removed };
    }
    const body = diffBody(input.diff ?? "");
    const added = body.filter((l) => l.startsWith("+")).length;
    const removed = body.filter((l) => l.startsWith("-")).length;
    return { path, relPath, diff: body.join("\n"), added, removed };
  }

  // `apply_patch`'s real own input carries Codex's own
  // multi-file `patch` text (`*** Begin Patch` ... `*** End Patch`,
  // crates/omnix/src/tools/apply_patch.rs's doc comment), not the single
  // `{path, diff}` shape `patchRow` above assumes. Test fixtures
  // and a delegated Edit/Write's own
  // client-built row use that single shape, so this only splits
  // when a real `patch` field is present, and returns `[patchRow(input)]`
  // otherwise so every existing single-file caller is unchanged.
  patchRows(input) {
    // A Codex `file_change` item names its files in `changes`.
    if (Array.isArray(input?.changes)) return codexChangeRows(input.changes, this.cwd);
    const patch = input?.patch;
    if (typeof patch !== "string" || !patch.includes("*** Begin Patch")) {
      return [this.patchRow(input ?? {})];
    }
    return patchFileRows(patch, this.cwd);
  }

  // A user-authored line, kept apart from assistant prose so the two can
  // carry different colours (user turns in --ink, assistant prose
  // in --ink-2).
  //
  // `attachments` is the `user` item's own
  // `[{name, mime, path, bytes}]`; an image shows as a 64px thumbnail read
  // back through `GET /sessions/{id}/attachments/{file}` (so a replay draws
  // it again from the log alone), a text file as a chip with its name and
  // size, both above the text the way Claude's own card stacks them.
  //
  // Hovering the card shows the fork button, named "Fork
  // from here", whose tooltip says it forks before this message. It asks
  // app.js (`omnix:fork-from`) to fork the session just before this
  // message and put its text and files back in the fork's composer, as
  // Codex's backtrack and Claude Code's /rewind do; `ordinal` counts user
  // items, the same count in the log.
  pushUserTurn(text, attachments = []) {
    this.finishPartial();
    this.dropThinkingMarker();
    const el = this.pushEl("user-turn");
    noteChatUser();
    const ordinal = this.userTurnCount++;
    // A short name for screen readers; the tooltip says, in one
    // clause, that the fork holds what came before this message, never the
    // message itself.
    const fork = actionButton("fork", "Fork from here", () => {
      const detail = { ordinal, text, attachments };
      el.dispatchEvent(new CustomEvent("omnix:fork-from", { bubbles: true, detail }));
    }, "Fork before this message and edit it in a new session");
    fork.className = "user-fork";
    const glyph = fork.querySelector("svg");
    glyph.setAttribute("width", "16");
    glyph.setAttribute("height", "16");
    glyph.setAttribute("stroke-width", "1.5");
    el.appendChild(fork);
    if (attachments.length > 0) {
      const row = document.createElement("div");
      row.className = "user-attachments";
      for (const a of attachments) row.appendChild(this.attachmentChip(a));
      el.appendChild(row);
    }
    if (text) {
      const body = document.createElement("div");
      body.className = "user-turn-text";
      body.textContent = text;
      el.appendChild(body);
    }
    this.lines.push({ kind: "user-turn", el });
  }

  attachmentChip(a) {
    const file = String(a.path ?? "").split(/[\\/]/).pop();
    const size = sizeText(a.bytes ?? 0);
    if (String(a.mime ?? "").startsWith("image/")) {
      const button = document.createElement("button");
      button.type = "button";
      button.className = "user-thumb";
      button.setAttribute("aria-label", `Open ${a.name} full size`);
      button.title = `${a.name}, ${size}`;
      const sessionId = this.sessionId;
      attachmentUrl(sessionId, file)
        .then((url) => {
          const img = document.createElement("img");
          img.src = url;
          img.alt = a.name;
          button.appendChild(img);
          button.addEventListener("click", () => openImageOverlay(url, a.name));
        })
        .catch(() => {
          button.classList.add("is-missing");
          button.textContent = a.name;
        });
      return button;
    }
    const chip = document.createElement("span");
    chip.className = "user-file-chip";
    chip.title = a.name;
    const name = document.createElement("span");
    name.className = "user-file-name";
    name.textContent = a.name;
    const bytes = document.createElement("span");
    bytes.className = "user-file-size";
    bytes.textContent = size;
    chip.append(fileGlyph(), name, bytes);
    return chip;
  }

  // A row a mod logs for the transcript. While a reply streams
  // it waits, and lands once an item ends the reply (`REPLY_ENDS`), before
  // that item (a tool call after the reply follows the row); a `reset`
  // drops the failed partial first, and a
  // mid reply item (a stall, usage, context) keeps it waiting, so the reply
  // stays one message.
  pushRowAfterReply(text) {
    // Rows logged earlier and still held keep this one behind them.
    if (this.partialEl || this.heldRows?.length) {
      (this.heldRows ??= []).push(text);
    } else {
      this.pushNotice(text);
    }
  }

  apply(type, data) {
    if (this.heldRows?.length && REPLY_ENDS.has(type)) {
      this.finishPartial();
      for (const text of this.heldRows.splice(0)) this.pushNotice(text);
    }
    this.applyItem(type, data);
    if (this.heldRows?.length && type === "reset") {
      for (const text of this.heldRows.splice(0)) this.pushNotice(text);
    }
  }

  applyItem(type, data) {
    // A silence line (`turn.stalled`) stays only while the silence lasts:
    // any later item of the turn means output resumed, so it goes.
    if (this.stalledLine && type !== "turn.stalled") {
      this.stalledLine.el.remove();
      this.lines.splice(this.lines.indexOf(this.stalledLine), 1);
      this.stalledLine = null;
    }
    // The first and last server `ts` this turn logged (tool items carry
    // one), so a replayed turn's "Worked for" reads the real span rather
    // than how fast the replay drained.
    if (typeof data?.ts === "number" && this.turnTs) {
      this.turnTs.first = Math.min(this.turnTs.first ?? data.ts, data.ts);
      this.turnTs.last = Math.max(this.turnTs.last ?? data.ts, data.ts);
    }
    switch (type) {
      // The server logs and broadcasts the user's text as its own item, so
      // history and live turns both draw the bubble from here; the composer
      // never pushes it locally or the live event would draw it twice.
      case "user":
        // A turn that ended with no usage (a blocked prompt, a provider
        // error) must not leave its divider owed to this one.
        this.turnDonePending = false;
        this.pendingUsage = null;
        if (!data.steer) {
          this.checkpointTurn = null;
          this.checkpointFiles = [];
        }
        this.turnStartedAt = Date.now();
        this.turnTs = { first: null, last: null };
        this.resetConsecutive();
        // A turn an `asyncRewake` hook started is a System
        // line, never the person's bubble.
        if (data.system === true) {
          this.pushSystemTurn(data.text ?? "");
          break;
        }
        this.pushUserTurn(data.text ?? "", data.attachments ?? []);
        // A turn the goal or a loop started;
        // A message a parent agent sent.
        {
          const label = turnLabel(data);
          if (label) this.lines[this.lines.length - 1].el.prepend(label);
        }
        break;
      // A best of N's start line and its
      // compare card, each drawn from its own item.
      case "best_of": {
        this.finishPartial();
        this.resetConsecutive();
        const el = bestOfLine(data);
        this.appendLine(el);
        this.lines.push({ kind: "notice", el });
        this.scrollToEnd();
        break;
      }
      case "best_of.result": {
        this.finishPartial();
        this.resetConsecutive();
        const el = compareCard(data, { flash });
        this.appendLine(el);
        this.lines.push({ kind: "compare", el });
        this.scrollToEnd();
        break;
      }
      case "text.delta":
        this.dropThinkingMarker();
        this.appendPartial(data.text ?? "");
        break;
      case "reasoning":
        this.finishPartial();
        if (!this.lastIsThinking()) {
          this.pushThinking();
        }
        break;
      case "tool.call": {
        this.finishPartial();
        this.dropThinkingMarker();
        // The group this call itself lands in (its *parent*, if any) is
        // resolved before a new group for an `Agent` call is opened, so a
        // nested `Agent` call is recorded as one of the outer group's own
        // rows, then starts a group positionally inside it.
        const parentGroupId = this.resolveGroupId(data);
        if (data.name === "agent_done") {
          // The synthetic pair the loop appends when a background child
          // ends (docs/omnix.md 4.16): one line naming the child, its
          // result text arrives on the matching tool.result.
          this.agentDoneIds.add(data.id);
          this.pushAgentDone(data.input ?? {}, this.targetFor(parentGroupId));
          this.recordGroupActivity(parentGroupId, "Agent finished", null);
          break;
        }
        // `Task` is Claude Code's former name for its Agent tool.
        if (data.name === "Agent" || data.name === "Task") {
          this.openAgentGroup(data.id, data.input ?? {}, this.targetFor(parentGroupId), data.ts);
          this.recordGroupActivity(parentGroupId, "Agent", this.toolChipText(data.input));
          break;
        }
        const twin = this.twinOf(data);
        if (twin) {
          // The pair's second arrival: alias its call id onto the first
          // row's own pending state, so whichever id's `tool.result` lands
          // first resolves that one row and the other is dropped silently
          // (`twinAliases`/`twinResolvedPrimary` below), instead of pushing
          // a second call row and a second result row for the same call.
          twin.matched = true;
          const primaryId = twin.id;
          this.twinAliases.set(data.id, primaryId);
          const state = this.pendingToolCalls.get(primaryId);
          if (state) {
            this.pendingToolCalls.set(data.id, state);
            // Omnix's own writer ran it through the bridge: not the CLI's.
            if (!data.delegated) state.cardEl.querySelector(".tool-card-delegated")?.remove();
          }
          break;
        }
        // A bridged `mcp__omnix__` call that arrived first reads as its
        // bare twin everywhere.
        const callName = normalizeToolName(data.name);
        {
          if (parentGroupId == null) this.ensureActivityWrapper();
          const el = this.pushToolCard(
            data.name,
            data.input,
            this.targetFor(parentGroupId),
            data.id,
            !!data.delegated,
            data.ts,
          );
          if (parentGroupId == null) {
            this.trackTopLevelToolCall(callName, el, this.toolChipText(data.input), data.id, data.input);
            if (el.dataset.read != null) joinReadRun(el, this.cwd);
            markSoleRuns(this.activityWrapper?.bodyEl);
          }
          if (TWINNED_TOOLS.has(normalizeToolName(data.name))) {
            this.openTwins.push({ id: data.id, name: data.name, input: data.input, matched: false });
          }
        }
        this.recordGroupActivity(parentGroupId, callName, this.toolChipText(data.input));
        if (callName === "apply_patch" || callName === "file_change") {
          this.pendingPatches.set(data.id, data.input ?? {});
        } else if (callName === "Edit" || callName === "Write") {
          // A delegated `Edit`/`Write` carries no diff of its own,
          // so one is built client side here (the LCS in `diff.js`) and
          // fed into the same pendingPatches -> tool.result -> files
          // changed pipeline `apply_patch` already uses below, rather than
          // a second, parallel path.
          this.pendingPatches.set(data.id, delegatedEditRow(callName, data.input ?? {}));
        }
        break;
      }
      case "tool.result": {
        this.finishPartial();
        // A result for a call nobody answered is a Stop that
        // cancelled it while it waited (a fork's closing results never
        // reach here: its marker drops what the copy left asked).
        if (this.pendingApprovalInputs.has(data.id)) this.cancelParked(data.id);
        if (this.twinAliases.has(data.id)) {
          const primaryId = this.twinAliases.get(data.id);
          this.twinAliases.delete(data.id);
          this.pendingToolCalls.delete(data.id);
          if (this.twinResolvedPrimary.has(primaryId)) {
            // The twin's own result already closed the merged row.
            break;
          }
          data = { ...data, id: primaryId };
        } else if (this.twinResolvedPrimary.has(data.id)) {
          // The primary's own result after its twin's closed the row (the
          // bridge answers before the CLI reports): one card, one verdict.
          this.twinResolvedPrimary.delete(data.id);
          break;
        }
        const open = this.openTwins.findIndex((twin) => twin.id === data.id);
        if (open >= 0) {
          this.twinResolvedPrimary.add(data.id);
          this.openTwins.splice(open, 1);
        }
        // The result replaces the live output it streamed.
        this.dropLive(data.id);
        // What a result says about a child
        // (its files, its checked answer) reaches its card.
        noteChildResult(data);
        if (this.agentDoneIds.has(data.id)) {
          this.agentDoneIds.delete(data.id);
          this.finishAgentDone(contentPreviewText(data.content), data.forked === "source", data);
          break;
        }
        if (this.agentGroups.has(data.id)) {
          // The Agent call's own result closes the group: no
          // separate row for it, the group header itself moves to Done.
          // A batch's reads as its tally.
          this.closeAgentGroup(
            data.id,
            batchSummary(data.content) ?? contentPreviewText(data.content),
            !!data.is_error,
            data.ts,
            forkClosing(data) === "Interrupted",
          );
          break;
        }
        const callState = this.pendingToolCalls.get(data.id);
        data = withObjectContent(callState?.name ?? data.name, data, callState?.input);
        const groupId = this.resolveGroupId(data);
        const patchInput = this.pendingPatches.get(data.id) ?? null;
        this.pendingPatches.delete(data.id);
        // The row's own elapsed excludes any
        // span the call spent parked on `approval.needed` (`parkedMs`, plus
        // whatever is still open if the result somehow lands before its own
        // `decision`, which should not happen but must not under count
        // either): the tool's own time, not the time it waited on a person.
        const state = this.pendingToolCalls.get(data.id);
        let elapsedMs = null;
        if (state) {
          if (state.tickHandle) clearInterval(state.tickHandle);
          // A replayed session's items arrive back to back, so
          // `Date.now()` at the call and at the result read almost the same
          // instant (the 0.0s bug). The server logs a `ts` on both
          // (docs/omnix.md 4.10, "tool.call"/"tool.result"), and only that real
          // wall clock gap is shown: an end with no stamp (a log from
          // before the field) gives no duration, as the plugin rule says,
          // never a "0ms" the call never took.
          if (state.stamped && typeof data.ts === "number") elapsedMs = callElapsed(state, data.ts);
          this.pendingToolCalls.delete(data.id);
        }
        // The result fills into the SAME bordered card its call
        // built (`fillToolCardResult`), never a second, separate row (an
        // "orphaned result row").
        const failed = this.fillToolCardResult(state, data, elapsedMs);
        const closed = forkClosing(data);
        // A child agent tool's result in one line.
        const agentSummary = closed ? null : agentResultSummary(state?.name, data);
        if (agentSummary && state) {
          const line = document.createElement("div");
          line.className = "tool-card-agent-summary";
          if (agentSummary.error) line.classList.add("is-error");
          line.textContent = agentSummary.text;
          state.cardEl.appendChild(line);
        }
        const denied = !!state?.denied || data.content?.status === "declined";
        // A read that failed or never ran leaves its run of reads
        // and stays its own row, as Codex keeps a nonzero exit visible.
        if (failed || denied || closed || state?.interrupted) this.leaveReadRun(state);
        this.recordGroupActivity(groupId, failed ? "error" : "result", null);
        let rows = null;
        if (patchInput && !data.is_error && !denied && !closed) {
          // `patchRows` (plural) so a real multi-file
          // `apply_patch` call lands one "files changed" row per file.
          // A Codex `file_change` names its files again on completion.
          const kind = writeKind(state?.name, data.content);
          const source = Array.isArray(data.content?.changes) ? data.content : patchInput;
          // A Write that replaced a file removed lines its call never
          // carried, so its row claims no count rather than "+N -0".
          const overwrote = kind === "update" && state?.name === "Write";
          // A Write whose result says it created its file confirms it new.
          const flags = { ...(overwrote ? { uncounted: true } : {}), ...(kind === "add" ? { created: true } : {}) };
          rows = this.patchRows(source).map((row) => (kind ? { ...row, kind, ...flags } : row));
          // A deleted file's lines come back in the result
          // (`apply_patch`'s `deleted`), so its row reads -N.
          const deleted = new Map(
            (Array.isArray(data.content?.deleted) ? data.content.deleted : []).map((d) => [d.path, d.lines]),
          );
          // An Add the result lists in `replaced` overwrote a file already
          // there: an edit whose removed lines nobody counted. One it does
          // not list created its file (`created`), the only add a later
          // delete may net out of the turn (`mergeRowsByPath`); a Codex
          // add, or a log from before `replaced`, confirms neither.
          const replaced = Array.isArray(data.content?.replaced) ? new Set(data.content.replaced) : null;
          for (const row of rows) {
            // A move it lists in `replaced` landed on a file already there,
            // which that file's later delete must still name.
            if (row.from != null && replaced?.has(row.path)) row.overwrote = true;
            if (row.kind === "add" && replaced) {
              if (replaced.has(row.path)) Object.assign(row, { kind: "update", uncounted: true });
              else row.created = true;
            }
            if (row.kind === "delete" && typeof deleted.get(row.path) === "number") {
              row.removed = deleted.get(row.path);
              delete row.uncounted;
            }
            this.turnPatches.push(row);
            this.sessionRows.push(row);
          }
          if (state) this.refreshDiffCard(state, rows);
        }
        // The streak's summary names only what happened. A call
        // that failed or was denied leaves every phrase, reads and writes
        // alike, and is carried by `· N failed` or `· N denied`; a write
        // that worked reads its result's own rows.
        if (state?.streak) {
          // A call a fork closed is no failure. One that
          // never ran leaves its verb's phrase for `· 1 not run`; one that
          // may have run in the source keeps it and adds `· 1 outcome
          // unknown`.
          const outcome =
            closed === "Not run"
              ? "not run"
              : closed && closed !== "Interrupted"
                ? "outcome unknown"
                : denied
                  ? "denied"
                  : state.interrupted
                    ? "interrupted"
                    : failed
                      ? "failed"
                      : "done";
          this.settleStreakCall(state.streak, data.id, outcome, rows);
        }
        break;
      }
      // The live output of a running command, drawn
      // in a box under its card, the newest 16 KiB kept; a
      // background job's output after its result shows there again.
      case "tool.delta": {
        const callId = this.twinAliases.get(data.call_id) ?? data.call_id;
        const card = this.cardsById.get(callId);
        if (!card || typeof data.text !== "string") break;
        let live = this.liveOutput.get(callId);
        if (!live) {
          const el = document.createElement("pre");
          el.className = "tool-card-live";
          el.setAttribute("aria-live", "off");
          el.dataset.callId = callId;
          // A card in a folded run of calls is hidden; a running call is
          // the run's newest, so its output sits right under the run, where
          // it shows whether the run is open or not. A background job's
          // output after its result belongs to its own card.
          const streakBody = this.pendingToolCalls.has(callId) ? card.closest(".activity-summary-body") : null;
          if (streakBody) streakBody.after(el);
          else card.appendChild(el);
          live = { el, text: "" };
          this.liveOutput.set(callId, live);
        }
        live.text = appendLive(live.text, data.text);
        live.el.textContent = live.text;
        live.el.scrollTop = live.el.scrollHeight;
        this.scrollToEnd();
        break;
      }
      // The streamed reply failed partway and the router
      // retries the step; the partial words go, the retry is said.
      case "reset":
        this.dropPartial();
        this.dropThinkingMarker();
        this.pushNotice(RESET_NOTICE);
        break;
      // A trust proposal's end, one line either way.
      case "trust.decided":
        this.finishPartial();
        this.pushNotice(trustDecidedText(data));
        break;
      case "approval.needed":
        // A trust proposal parks no tool call and leaves no
        // decision line; `trust.decided` says how it ended.
        if (data.kind === "trust" || data.name === "trust") break;
        // A parked call's own row shows "waiting on you" instead of
        // a ticking count for the span until its `decision` lands.
        this.parkToolCall(data.tool_call_id);
        // Stashed so the matching `decision`
        // item, which carries no `input` of its own, can still show a path
        // chip in its own decision line.
        this.pendingApprovalInputs.set(data.tool_call_id, { name: data.name ?? null, input: data.input ?? null });
        // Auto mode's ask reason rides on this same
        // item to the approval card (`app.js` shows it right after this).
        if (this.autoAsks.has(data.tool_call_id)) {
          data.auto_reason = this.autoAsks.get(data.tool_call_id);
          this.autoAsks.delete(data.tool_call_id);
        }
        break;
      // Auto mode's judgement of a call, one muted line
      // on the call's own card above its result (docs/omnix.md 4.10's
      // `auto.decision` row), drawn from the log item alone so a replay
      // draws it the same.
      case "auto.decision": {
        const callId = this.twinAliases.get(data.call_id) ?? data.call_id;
        const state = this.pendingToolCalls.get(callId);
        const card = state?.cardEl ?? this.cardsById?.get(callId) ?? null;
        const { text, error } = autoDecisionText(data);
        let line;
        if (card) {
          line = document.createElement("div");
          line.className = "tool-card-auto";
          const result = state?.resultWrap;
          if (result && result.parentNode === card) card.insertBefore(line, result);
          else card.appendChild(line);
        } else {
          this.finishPartial();
          line = this.pushEl("tool-card-auto");
          this.lines.push({ kind: "auto-decision", el: line });
        }
        if (error) line.classList.add("is-error");
        line.textContent = text;
        if (data.verdict === "ask" && data.reason) this.autoAsks.set(data.call_id, data.reason);
        break;
      }
      case "decision": {
        if (data.name === "trust") break;
        // Every closed approval leaves one permanent line, as
        // Codex does (`history_cell/approvals.rs`): "this time" apart from
        // "for this session", a denial with its note. The line sits above
        // the group holding the decided call (`pushDecisionLine`), as Codex
        // writes the approval before the exec cell, and the group stays
        // whole, so one run of commands still reads as one line.
        this.unparkToolCall(data.tool_call_id);
        const state = this.pendingToolCalls.get(data.tool_call_id);
        if (!data.allow && state) {
          state.denied = true;
          this.recordStreakCall(state, data.tool_call_id);
          if (state.streak) this.settleStreakCall(state.streak, data.tool_call_id, "denied");
        }
        this.pushDecisionLine(data.allow ? (data.remember ? "session" : "once") : "denied", data);
        break;
      }
      case "route":
        // No "Routed to <model>." notice is drawn (the Claude desktop app shows
        // no such line in the flow); the route is
        // kept only for a later delegated row's own provider mark, reachable
        // through the model chip's own popover, not a transcript line.
        this.currentRoute = data;
        break;
      case "compaction":
        this.pushNotice(compactionNoticeText(data));
        break;
      // The marker a fork's log carries after the copied
      // items; the error results closing any call the cut left open follow.
      case "fork": {
        this.finishPartial();
        this.dropThinkingMarker();
        // The copy may end mid turn, with no `turn.done`: its edits are the
        // source's, so their card closes here, above the marker, and its
        // usage never reaches the fork's first turn.
        if (this.turnPatches.length > 0) {
          this.pushFilesChangedCard(this.turnPatches);
          this.turnPatches = [];
        }
        // The copied turns' snapshots stay with the source (docs/omnix.md 4.10's
        // undo row), so none of their cards offers Undo here.
        this.undoCards.clear();
        this.checkpointTurn = null;
        this.checkpointFiles = [];
        this.turnRows = new Map();
        this.undoCards.setBusy("");
        this.pendingUsage = null;
        this.turnDonePending = false;
        // An approval the copy ended on was never answered here: the fork
        // closes it as not run, never as a cancel.
        this.pendingApprovalInputs.clear();
        this.pushNotice("Forked from ");
        const el = this.lines[this.lines.length - 1].el;
        el.classList.add("is-fork");
        const link = document.createElement("button");
        link.type = "button";
        link.className = "notice-link";
        link.textContent = data.title ?? "New session";
        link.dataset.source = data.source;
        link.title = "Open the session this was forked from";
        link.addEventListener("click", () => {
          el.dispatchEvent(new CustomEvent("omnix:open-session", { bubbles: true, detail: { id: data.source } }));
        });
        el.appendChild(link);
        break;
      }
      case "context":
        this.pushNotice(contextNoticeText(data));
        break;
      // The server's list of the turn's files, logged just before
      // its `turn.done`, lets the turn's card offer Undo; `undo` and `redo`
      // redraw that card and move the running totals, never a line of their
      // own. The `checkpoint` item alone offers nothing: the turn may still
      // end with no file to undo.
      case "checkpoint.files":
        if (typeof data.turn === "string" && Array.isArray(data.files)) {
          this.checkpointTurn = data.turn;
          this.checkpointFiles = data.files.filter((f) => typeof f === "string");
        }
        break;
      case "undo":
      case "redo":
        if (typeof data.turn === "string" && this.undoCards.set(data.turn, type === "undo")) {
          this.shiftTurnRows(data.turn, type === "undo");
        }
        break;
      case "usage":
        // A goal's judgement or a handoff's draft (`kind`) is the
        // session's spend, never a turn's: it draws no divider.
        if (data?.kind) break;
        if (this.turnDonePending) {
          this.pushWorkedForDivider(data);
          this.turnDonePending = false;
        } else {
          this.pendingUsage = data;
        }
        break;
      // The turn's CLI went silent past the
      // server's `stall_warn_secs`. A muted system line until output
      // resumes (above).
      case "turn.stalled":
        this.pushNotice(stalledText(data?.silent_secs));
        this.stalledLine = this.lines[this.lines.length - 1];
        break;
      // The usage guard saw a provider's quota window jump
      // while this turn ran; the approval that parks it follows.
      case "turn.guard":
        this.pushNotice(guardText(data));
        break;
      // A monitor's lines, one muted line per batch.
      case "monitor.event":
        this.pushNotice(monitorText(data));
        break;
      case "turn.done":
        this.finishPartial();
        this.dropThinkingMarker();
        // Live output of a call the turn closed without a
        // result goes with the turn.
        for (const callId of [...(this.liveOutput?.keys() ?? [])]) this.dropLive(callId);
        this.cancelParked();
        this.settlePendingCalls();
        if (data.stop?.reason === "aborted") {
          this.interruptOpenAgentGroups(data.ts);
          this.pushNotice("Turn aborted.");
        }
        // A reopen closed a turn a dead server left open.
        if (data.stop?.reason === "crash") this.pushNotice(CRASH_NOTICE);
        // A turn that ended on an error with no `error` item to say so
        // still says it once, in the same error ink as an `Error:` notice.
        if (data.stop?.reason === "error" && !this.turnErrorShown) {
          this.pushNotice("The turn ended with an error.", true);
        }
        this.turnErrorShown = false;
        // A file the server names that no patch row shows (a command's
        // writes) gets a row without counts, so the card lists every file
        // its Undo writes back; a turn that wrote only through a command
        // has only such rows. Both sides are keyed as mergeRowsByPath keys
        // a row (`fileKey`: `.` dropped, `..` resolved, an absolute path
        // made relative), so `./a.rs` or `src/../a.rs` is the server's
        // `a.rs`. A move row's `relPath` is its display `old → new`, so it
        // shows both of its display paths, `was` and `now`; turnPatches
        // holds the raw per-call rows, so every hop of a chained move
        // a → b → c counts as shown.
        if (this.turnPatches.length > 0 || (this.checkpointTurn && this.checkpointFiles.length > 0)) {
          const key = (p) => fileKey(this.cwd, String(p));
          const shown = new Set(
            this.turnPatches.flatMap((r) => (r.now != null ? [r.was, r.now] : [r.path])).map(key),
          );
          const extra = this.checkpointTurn ? this.checkpointFiles.filter((f) => !shown.has(key(f))) : [];
          this.pushFilesChangedCard(this.turnPatches, extra);
          this.turnPatches = [];
        }
        if (this.pendingUsage) {
          this.pushWorkedForDivider(this.pendingUsage);
          this.pendingUsage = null;
        } else {
          this.turnDonePending = true;
        }
        this.completedTurns += 1;
        // No "How is this session going?" row is pushed: it would be wired to
        // nothing, and the Claude desktop app shows no such row.
        break;
      // A `!` line's card, drawn from its `shell` item alone
      // (`tui_routes::shell` logged it), so a line the terminal client ran
      // draws here too; the running card this client drew meanwhile goes.
      case "shell":
        this.finishPartial();
        this.resetConsecutive();
        // Only this client's own line's card goes; a line another client
        // logged meanwhile leaves it running.
        if (this.shellRunningCard?.dataset.command === data?.command) this.clearShellRunning();
        this.pushShellCard(shellFields(data));
        break;
      // A hook that ran apart from its event's path (an
      // async command hook, an agent hook), one muted row.
      case "hook":
        this.finishPartial();
        this.pushNotice(hookRowText(data));
        this.lines[this.lines.length - 1].el.classList.add("is-hook");
        break;
      case "session": {
        // A typed child's note: a model hint the route does not
        // offer, or fields it does not apply, one notice line per sentence.
        for (const line of agentNoteLines(data)) this.pushNotice(line);
        break;
      }
      case "error":
        this.finishPartial();
        this.dropThinkingMarker();
        // No notification item exists on the
        // log (docs/omnix.md 4.10), so a background notice rides
        // the `error` item's own optional `notice` field instead of a new
        // item kind; `notice: true` gets the full width accent card, a
        // plain error keeps the shared notice-style paragraph in danger.
        // A hook's own message (a prompt a UserPromptSubmit hook blocked)
        // is that shared line too, as Claude Code shows it under the
        // prompt, never the accent card a user turn could be taken for.
        // A refused settings file is a warning line
        // naming the file, never a failed turn.
        if (errorShape(data) === "settings") {
          this.pushNotice(data.message ?? "");
          this.lines[this.lines.length - 1].el.classList.add("is-warning");
        } else if (data.hook) {
          this.pushNotice(data.message ?? "", true);
        } else if (data.notice) {
          this.pushNotificationCard(data.message ?? "");
        } else {
          // A plain error ends the turn, so every call still out is cut
          // with it.
          this.cancelParked();
          this.settlePendingCalls();
          this.turnErrorShown = true;
          // An expired CLI login says how to fix it
          // on its own line under the error.
          const { message, fix } = errorLines(data);
          this.pushNotice(`Error: ${message}`, true);
          if (fix) {
            this.pushNotice(fix);
            this.lines[this.lines.length - 1].el.classList.add("is-fix");
          }
        }
        break;
      default: {
        // usage is consumed by the status line, not the transcript. A
        // plugin's declared kind draws through plugins.js.
        const render = pluginRenderer(type);
        if (render) {
          this.finishPartial();
          this.resetConsecutive();
          render(data, this.pushEl("plugin-line"));
        }
        break;
      }
    }
  }

  // A delta only appends to `partialText` and asks
  // for one animation frame; the frame parses and draws once, however many
  // deltas landed in it. The parse starts at `partialStableAt`, the line
  // after the last block whose ending line is complete: the parser keeps no
  // state between blocks, so the tail parses exactly as it would inside the
  // whole reply, and a block before the cut is drawn once and never again.
  // An open code fence draws as plain text until it closes.
  appendPartial(text) {
    this.partialText += text;
    if (!this.partialEl) {
      this.resetConsecutive();
      this.partialEl = this.pushEl("paragraph markdown-body");
    }
    // The deadline runs from the first buffered delta: later ones never
    // push the flush back.
    if (!this.partialDirty) this.partialSince = performance.now();
    this.partialDirty = true;
    this.schedulePartial();
  }

  // One flush per batch of deltas, adaptive (the Hermes rule): a flush
  // waits at least one frame and three times what the last one cost,
  // capped at 250 ms from the first buffered delta, so a slow machine or a
  // huge reply paints less often instead of sticking a frame. A hidden or
  // minimised window draws nothing: the text keeps buffering and
  // `visibilitychange` draws it once on return, so a minimised Omnix costs
  // a string append per token.
  schedulePartial() {
    if (this.partialFrame || document.hidden) return;
    this.partialFrame = true;
    requestAnimationFrame(() => {
      this.partialFrame = false;
      if (!this.partialDirty || !this.partialEl) return;
      const now = performance.now();
      const gap = Math.min(PARTIAL_GAP_CAP_MS, Math.max(FRAME_MS, 3 * this.partialCost));
      if (now - this.partialFlushedAt < gap && now - this.partialSince < PARTIAL_GAP_CAP_MS) {
        this.schedulePartial();
        return;
      }
      this.flushPartial(false);
      // Measured from the frame's start, so the one frame floor is one
      // frame, not two.
      this.partialFlushedAt = now;
      this.partialCost = performance.now() - now;
      if (this.pinnedToBottom) this.scrollToEndNow();
    });
  }

  // Draws what `partialText` holds now. `final` draws every block as the
  // finished reply would, an unclosed fence highlighted too.
  flushPartial(final) {
    if (!this.partialEl) return;
    this.partialDirty = false;
    const fresh = this.partialText.slice(this.partialDrawn);
    this.partialDrawn = this.partialText.length;
    // Fast path: a chunk with no markdown character, inside a paragraph
    // that did not end on one, cannot change how anything before it
    // parses; it lands as a text node and the next real parse redraws.
    const tailEl = this.partialTailEls.at(-1);
    const line = this.partialText.slice(this.partialText.lastIndexOf("\n") + 1);
    if (!final && this.partialTailEls.length === 1 && tailEl.tagName === "P"
      && !MARKDOWN_CHAR.test(fresh) && !MARKDOWN_CHAR.test(this.partialText.at(-fresh.length - 1) ?? "\n")
      && !LINE_START_MARK.test(line)) {
      tailEl.appendChild(document.createTextNode(fresh));
      return;
    }
    const tail = this.partialText.slice(this.partialStableAt);
    const lines = tail.split("\n");
    const { blocks, ends } = final && this.partialStableAt === 0 ? finishedBlocks(tail, lines) : scanMarkdownBlocks(lines);
    const last = lines.length - 1;
    let stable = 0;
    while (stable < blocks.length && ends[stable] < last) stable += 1;
    for (const el of this.partialTailEls) el.remove();
    this.partialTailEls = [];
    for (let i = 0; i < stable; i += 1) {
      this.partialEl.appendChild(renderMarkdownBlock(blocks[i]));
    }
    for (let i = stable; i < blocks.length; i += 1) {
      const el = renderMarkdownBlock(blocks[i], !final);
      this.partialEl.appendChild(el);
      this.partialTailEls.push(el);
    }
    if (stable > 0) {
      let at = 0;
      for (let i = 0; i < ends[stable - 1]; i += 1) at += lines[i].length + 1;
      this.partialStableAt += at;
    }
  }

  clearPartial() {
    this.partialEl = null;
    this.partialText = "";
    this.partialTailEls = [];
    this.partialStableAt = 0;
    this.partialDrawn = 0;
    this.partialDirty = false;
    this.partialCost = 0;
    this.partialFlushedAt = -Infinity;
  }

  // A `reset` drops the reply streaming since the step
  // began, never a finished one.
  dropPartial() {
    this.partialEl?.remove();
    this.clearPartial();
  }

  dropLive(callId) {
    const live = this.liveOutput?.get(callId);
    if (!live) return;
    live.el.remove();
    this.liveOutput.delete(callId);
  }

  // A finished assistant paragraph gets the copy/share icons under it (spec
  // section 4, "under an assistant message on hover"); a user turn or a
  // thinking marker never does.
  finishPartial() {
    if (this.partialEl) {
      this.flushPartial(true);
      // "copy markdown source" copies the raw text the model sent,
      // not `textContent` off the rendered HTML (which has already lost
      // every `**`/`` ` ``/`#` marker), one row per whole message.
      this.pushAssistantActions(this.partialEl, this.partialText);
    }
    this.clearPartial();
  }

  pushAssistantActions(afterEl, sourceText = null) {
    const row = document.createElement("div");
    row.className = "assistant-actions";
    const copy = actionButton("copy", "Copy", () => {
      navigator.clipboard?.writeText(sourceText ?? afterEl.textContent ?? "").catch(() => {});
    });
    // The disabled "Share" button under every message is a dead
    // control the Claude desktop app never shows; dropped rather than shown disabled.
    row.append(copy);
    afterEl.after(row);
  }

  lastIsThinking() {
    const last = this.lines[this.lines.length - 1];
    return !!last && last.kind === "thinking";
  }

  dropThinkingMarker() {
    if (this.lastIsThinking()) {
      const last = this.lines.pop();
      last.el.remove();
    }
  }

  pushThinking() {
    this.resetConsecutive();
    const el = this.pushEl("thinking");
    el.textContent = "thinking";
    this.lines.push({ kind: "thinking", el });
  }

  // The shared system notice style: a plain paragraph, `--danger`
  // when `isError`, everything else in default ink, so a top level `error`
  // and a tool result's own `is-error` row read the same way.
  // Compaction, a context edit, a route
  // change and an aborted turn all share this one style too, in default
  // ink.
  // A `system: true` turn's text under a quiet System label,
  // with no fork button; it still counts among the user items a fork's
  // ordinal counts, as the log does.
  pushSystemTurn(text) {
    this.finishPartial();
    this.dropThinkingMarker();
    this.userTurnCount++;
    const el = this.pushEl("notice");
    el.classList.add("is-system");
    el.appendChild(turnLabel({ system: true }));
    const body = document.createElement("div");
    body.className = "system-turn-text";
    body.textContent = text;
    el.appendChild(body);
    this.lines.push({ kind: "notice", el });
  }

  pushNotice(text, isError = false) {
    this.resetConsecutive();
    const el = this.pushEl("notice");
    if (isError) el.classList.add("is-error");
    el.textContent = text;
    this.lines.push({ kind: "notice", el });
  }

  // The one permanent line a closed approval leaves, drawn only
  // from log items so a replay draws it word for word: `kind` is "once",
  // "session", "denied" or "cancelled"; `data` the `decision` item's data
  // (`{tool_call_id, name, allow, remember, note?}`), or for a cancel the
  // call's id alone. The tool's path or command comes from the matching
  // `approval.needed` stashed earlier, since a `decision` carries no
  // `input`. Codex's glyph leads (✔ or ✘), then "Allowed the edit to
  // src/lib.rs this time", "Allowed running cargo test for this session",
  // `Denied reading .env: "use the sample"`, "Cancelled running rm -rf
  // build". Only a command target is mono. Every line sits right above the
  // group holding its call, an allow, a denial and a cancel alike, and
  // leaves that group open, so an approval never cuts a run of calls in
  // two. A call drawn in no group, or in a group that later items already
  // closed (the line would land above newer content), gets its line at the
  // end, closing any open streak so it stays in time order.
  pushDecisionLine(kind, data) {
    const owner = this.pendingToolCalls.get(data.tool_call_id)?.streak ?? null;
    const last = this.lines[this.lines.length - 1]?.el;
    const streak = owner && (owner === this.activityWrapper || owner.el === last) ? owner : null;
    const asked = this.pendingApprovalInputs.get(data.tool_call_id) ?? null;
    this.pendingApprovalInputs.delete(data.tool_call_id);
    let el;
    if (streak?.el.parentNode) {
      el = document.createElement("div");
      el.className = "line decision";
      streak.el.before(el);
    } else {
      this.resetConsecutive();
      el = this.pushEl("decision");
    }
    const allowed = kind === "once" || kind === "session";
    if (!allowed) el.classList.add("is-denied");
    const glyph = document.createElement("span");
    glyph.className = "decision-glyph";
    glyph.textContent = allowed ? "✔" : "✘";
    const name = data.name ?? asked?.name ?? null;
    const tool = name ? normalizeToolName(name) : null;
    const category = toolCategory(tool ?? "");
    const verb = { once: "Allowed", session: "Allowed", denied: "Denied", cancelled: "Cancelled" }[kind];
    let named = this.chipDisplay(asked?.input ?? null)?.text ?? null;
    if (category === "write" && asked?.input) {
      // A patch names its files only in its text: the one file it writes,
      // or how many, as the files changed card counts them.
      const edit = tool === "Edit" || tool === "Write" ? delegatedEditRow(tool, asked.input) : asked.input;
      const rows = this.patchRows(edit);
      if (rows.length === 1 && rows[0].path !== "?") named = rows[0].relPath ?? relativePath(this.cwd, rows[0].path);
      else if (rows.length > 1) named = countPhrase(rows.length, "file");
    }
    const [lead, target] = decisionPhrase(verb, category, named, tool);
    el.replaceChildren(glyph, ` ${lead}`);
    if (target && category === "run") {
      const code = document.createElement("code");
      code.textContent = target;
      el.append(code);
    } else {
      el.append(target);
    }
    if (kind === "once") el.append(" this time");
    if (kind === "session") el.append(" for this session");
    if (kind === "denied" && typeof data.note === "string" && data.note) {
      if (el.lastChild?.nodeName === "CODE") el.lastChild.classList.add("chip-before-note");
      el.append(`: "${data.note}"`);
    }
    const at = streak ? this.lines.findIndex((line) => line.el === streak.el) : -1;
    this.lines.splice(at < 0 ? this.lines.length : at, 0, { kind: "decision", el });
  }

  // Each approval still asked when its call closes (`callId`) or
  // its turn ends (every one) was cancelled: a Stop while it waited, or a
  // turn cut some other way. Its call leaves the streak's wording, as a
  // denial does, since the line names it.
  cancelParked(callId = null) {
    const ids = callId == null ? Array.from(this.pendingApprovalInputs.keys()) : [callId];
    for (const id of ids) {
      this.unparkToolCall(id);
      this.recordStreakCall(this.pendingToolCalls.get(id), id);
      this.pushDecisionLine("cancelled", { tool_call_id: id });
    }
  }

  // A call its decision line names: the streak it sits in counts it in no
  // phrase and no tally.
  recordStreakCall(state, callId) {
    const call = state?.streak?.calls.get(callId);
    if (call) call.recorded = true;
  }

  // No notification item exists on the
  // log: the Codex style full width filled accent card, monospace
  // white-on-accent text, for an `error` item whose `notice: true` marks it
  // as a background notice rather than an in-line failure.
  pushNotificationCard(text) {
    this.resetConsecutive();
    const el = document.createElement("div");
    el.className = "notification-card";
    el.textContent = text;
    this.appendLine(el);
    this.lines.push({ kind: "notification", el });
    this.scrollToEnd();
  }

  pushAgentDone(input, target = null) {
    this.resetConsecutive();
    const el = this.pushEl("agent-done", target);
    const head = document.createElement("span");
    head.className = "verb";
    head.textContent = "Agent finished";
    el.appendChild(head);
    const childId = input.child_id ?? input.child ?? null;
    if (childId) {
      const link = document.createElement("button");
      link.type = "button";
      link.className = "agent-link";
      link.textContent = "View transcript";
      link.addEventListener("click", () => {
        this.container.dispatchEvent(
          new CustomEvent("omnix:select-session", { bubbles: true, detail: { id: childId } }),
        );
      });
      el.appendChild(link);
    }
    this.lastAgentDone = el;
    this.lines.push({ kind: "agent-done", el });
  }

  // A fork's own close of a background child it copied (docs/omnix.md 4.10,
  // `forked: "source"`): the child reports to the source session, so the
  // line says that instead of "Agent finished", its reason in the tooltip.
  finishAgentDone(text, toSource = false, data = null) {
    const el = this.lastAgentDone;
    if (!el) return;
    // A child that failed or was stopped says so, in the
    // error ink when it failed.
    const summary = toSource ? null : agentResultSummary("agent_done", data);
    if (summary) {
      el.querySelector(".verb").textContent = summary.text;
      if (summary.error) el.classList.add("is-error");
      this.lastAgentDone = null;
      return;
    }
    if (toSource) {
      const verb = el.querySelector(".verb");
      verb.textContent = "Agent reports to the source session";
      verb.title = String(text ?? "");
      this.lastAgentDone = null;
      return;
    }
    const first = String(text ?? "").split("\n").find((l) => l.trim()) ?? "";
    if (first) {
      const summary = document.createElement("span");
      summary.className = "agent-summary";
      summary.textContent = first;
      el.appendChild(summary);
    }
    this.lastAgentDone = null;
  }

  // A call and its eventual result render as ONE bordered
  // card (a tool-name header, then the body, readable fields for
  // Read/Grep/Glob/Edit/Write/Agent/spawn_agent, the command block for
  // Bash/run_command, a key-value list for anything else, never raw JSON;
  // then, once the result lands, a flat scrolling output area). The card
  // itself is never individually folded; only the streak's own
  // summary line (`ensureActivityWrapper`/`updateActivitySummaryLabel`)
  // folds, so opening it reveals every one of its calls already rendered.
  //
  // `callId`, optional: this call's own `tool_call_id`, wiring the card into
  // `pendingToolCalls` so it carries a live
  // elapsed count until its `tool.result`, reading "waiting on you" for any
  // span parked on `approval.needed`.
  pushToolCard(rawName, input, target = null, callId = null, delegated = false, ts = null) {
    const name = normalizeToolName(rawName);
    const card = document.createElement("div");
    card.className = "line tool-card";
    // A read may merge with its neighbours (`joinReadRun`),
    // keyed by the file it read (`fileKey`, so `./a.rs` and its absolute
    // path are one file).
    if (toolCategory(name) === "read") {
      const chip = toolChip(input);
      card.dataset.read = chip ? fileKey(this.cwd, chip.text) : `call:${callId}`;
      if (callId != null) card.dataset.callId = callId;
    }

    const header = document.createElement("div");
    header.className = "tool-card-header";
    // Icon consistency: every tool header gets the same
    // monochrome inline-SVG glyph for its own kind, never mixed (a
    // header with a mark beside one without would read as a defect). A call
    // "run by the vendor CLI, not Omnix's own ToolHandler" is
    // shown by a small muted "via <Provider>" label next to the name, not by
    // swapping the icon. A write's rows, known before the header is
    // drawn: an `apply_patch` that only adds files is headed "Write", the name
    // hooks see it under, as the delegated Write that creates a file is.
    let diffRows = null;
    if (name === "Edit" || name === "Write") {
      diffRows = this.patchRows(delegatedEditRow(name, input ?? {}));
    } else if (name === "apply_patch" || name === "file_change") {
      diffRows = this.patchRows(input ?? {});
    }
    const shownName =
      name === "apply_patch" && diffRows.length > 0 && diffRows.every((row) => row.kind === "add") ? "Write" : name;
    header.appendChild(toolKindGlyph(shownName));
    const nameEl = document.createElement("span");
    nameEl.className = "tool-card-name";
    nameEl.textContent = toolDisplayName(shownName);
    if (name === "spawn_agent") {
      // A spawn heads with its type and description, as Claude
      // Code heads its Agent row, never the internal tool name.
      nameEl.textContent = spawnHeading(input);
      nameEl.title = nameEl.textContent;
      nameEl.classList.add("spawn");
    }
    // Agents' wait, send and stop, headed by what they do to the
    // child, with a link to its transcript.
    const agentHeading = agentToolHeading(rawName);
    if (agentHeading) {
      nameEl.textContent = agentHeading;
      nameEl.classList.add("spawn");
    }
    // An MCP server's tool heads with its server as a chip
    // and its own name, the full `mcp__server__tool` on hover.
    const mcp = mcpToolParts(rawName);
    if (mcp) {
      const server = document.createElement("span");
      server.className = "tool-card-server";
      server.textContent = mcp.server;
      header.appendChild(server);
      nameEl.textContent = mcp.tool;
      nameEl.title = rawName;
    }
    header.appendChild(nameEl);
    if (delegated) {
      const via = document.createElement("span");
      via.className = "tool-card-delegated";
      via.textContent = this.delegatedLabel(name);
      via.title = "Run by the vendor CLI, not by Omnix";
      header.appendChild(via);
    }
    // A write's card of several files carries their
    // summed +N/-M once in the header, never repeated in the result body
    // below (`fillToolCardResult`). Edit and Write build their one row from
    // the call's own input, `apply_patch` and a Codex `file_change` one row
    // per file. A card of one file shows its count once, on the file's own
    // title, as Codex states a one-file patch's (+N -N) once.
    if (diffRows?.length > 1) header.appendChild(totalStatChip(diffRows));
    const statusEl = document.createElement("span");
    statusEl.className = "elapsed";
    header.appendChild(statusEl);
    card.appendChild(header);

    const body = document.createElement("div");
    body.className = "tool-card-body";
    if (isExecTool(name) && commandText(input) != null) {
      // The expanded card's command block, an inset darker box,
      // "$ " prefix, mono, hanging indent, the same tiny hand-written
      // highlighter the fenced code block uses (strings green, command
      // words blue, $VARS orange).
      body.appendChild(renderCommandBlock(commandText(input)));
    } else if (diffRows) {
      // One titled diff per file, in call order through the
      // same windowed-hunk view the files card uses, never a JSON dump.
      // Each title reads in the words the files changed card and
      // the approval card use ("Added notes.txt", "Deleted stale.txt"),
      // with that file's own +N -N. A file with no lines to show (a
      // deletion, a Codex change with no diff) shows its title alone.
      for (const fileRow of diffRows) {
        body.appendChild(fileTitle(fileRow));
        if (fileRow.kind !== "delete" && fileRow.diff) body.appendChild(renderInlineDiff(fileRow.diff));
      }
    } else if (name === "spawn_agent") {
      body.appendChild(fieldList(spawnAgentFields(input)));
    } else if (["Read", "Grep", "Glob", "read_file", "list_dir", "grep_files", "LS"].includes(name)) {
      body.appendChild(fieldList(readableToolFields(name, input, this.cwd)));
    } else {
      // Code-only item: an unknown tool gets a key-value list, never
      // `JSON.stringify`.
      body.appendChild(fieldList(genericFields(input)));
    }
    card.appendChild(body);
    const childId = agentHeading ? agentToolChild(input) : null;
    if (childId) {
      const link = document.createElement("button");
      link.type = "button";
      link.className = "agent-link";
      link.textContent = "View transcript";
      link.addEventListener("click", () => {
        this.container.dispatchEvent(
          new CustomEvent("omnix:select-session", { bubbles: true, detail: { id: childId } }),
        );
      });
      body.appendChild(link);
    }

    const resultWrap = document.createElement("div");
    resultWrap.className = "tool-card-result";
    resultWrap.hidden = true;
    card.appendChild(resultWrap);

    if (target && target !== this.container) target.appendChild(card);
    else this.appendLine(card);
    this.scrollToEnd();
    this.lines.push({ kind: "tool-call", el: card });

    if (callId != null) {
      // `ts` (from the `tool.call` item, when the server logged
      // one) is the real wall clock start, not the moment this client
      // happened to apply the item, so a replay ticks/measures from the
      // truth instead of "however fast the replay stream drained".
      const startedAt = typeof ts === "number" ? ts : Date.now();
      const state = {
        statusEl,
        startedAt,
        // Whether `startedAt` is the server's stamp: only then may a
        // stamped result's `ts` be measured against it.
        stamped: typeof ts === "number",
        parkedAt: null,
        parkedMs: 0,
        tickHandle: null,
        name,
        input,
        cardEl: card,
        resultWrap,
      };
      state.tickHandle = setInterval(() => this.renderCallStatus(callId), 1000);
      this.pendingToolCalls.set(callId, state);
      this.cardsById?.set(callId, card);
      this.renderCallStatus(callId);
    }
    return card;
  }

  // A small muted "via <Provider>" word
  // for a delegated row (the vendor CLI's own Read/Edit/Bash, run and
  // reported rather than executed by Omnix), read off the current route the
  // same way `marks.js`'s own `providerMark` picks a mark, falling back to
  // the generic "via CLI" when no route has been seen or it names no
  // known provider.
  delegatedLabel(name = null) {
    // A Codex item names its own vendor whatever the session's route says.
    if (name === "command_execution" || name === "file_change") return "via Codex";
    const provider = (this.currentRoute?.provider ?? "").toLowerCase();
    const model = (this.currentRoute?.model ?? "").toLowerCase();
    if (provider === "anthropic" || provider === "claude_code" || /^claude/.test(model)) return "via Claude";
    if (provider === "openai" || provider === "codex" || /^gpt/.test(model) || /^o\d/.test(model)) return "via Codex";
    return "via CLI";
  }

  // --- Pending tool calls ---

  // The row's own live status, ticking once a second while its call is
  // still running (never once it is parked, that interval left running
  // harmlessly re-renders the same "waiting on you" text) or reading
  // "waiting on you" for the span until a `decision` lands.
  renderCallStatus(callId) {
    const state = this.pendingToolCalls.get(callId);
    if (!state) return;
    state.statusEl.textContent =
      state.parkedAt != null
        ? "waiting on you"
        : `Running ${formatElapsed(Date.now() - state.startedAt - state.parkedMs)}`;
    state.statusEl.classList.toggle("is-parked", state.parkedAt != null);
  }

  parkToolCall(callId) {
    const state = this.pendingToolCalls.get(callId);
    if (!state || callId == null) return;
    state.parkedAt = Date.now();
    this.renderCallStatus(callId);
    this.markStreakParked(state, callId, true);
  }

  unparkToolCall(callId) {
    const state = this.pendingToolCalls.get(callId);
    if (!state || state.parkedAt == null) return;
    state.parkedMs += Date.now() - state.parkedAt;
    state.parkedAt = null;
    this.renderCallStatus(callId);
    this.markStreakParked(state, callId, false);
  }

  // A call still out when its turn ends (a CLI that died before
  // its item completed, a turn that erred) never gets a result, so its card
  // stops ticking at once and reads `Interrupted`, as Claude Code's tool
  // row reads once a turn is cut, with no output invented; its streak
  // counts it apart from what worked or failed. It states no duration:
  // `turn.done`'s `ts` is whole seconds against the call's milliseconds, so
  // a call started inside that second would read below zero, an `error`
  // carries none, and a replay's clock would read the hours since the call.
  settlePendingCalls() {
    // A bridged twin shares its first id's state under both ids: one word.
    const seen = new Set();
    for (const [callId, state] of this.pendingToolCalls) {
      this.pendingApprovalInputs.delete(callId);
      if (seen.has(state)) continue;
      seen.add(state);
      if (state.tickHandle) clearInterval(state.tickHandle);
      markToolCardInterrupted(state);
      state.statusEl.textContent = "";
      if (state.streak) this.settleStreakCall(state.streak, callId, "interrupted");
      this.leaveReadRun(state);
    }
    this.pendingToolCalls.clear();
  }

  // A read that did not succeed stays its own row: it leaves the run it
  // joined at its call, so only successful reads count in "Read N files".
  leaveReadRun(state) {
    if (state?.cardEl.dataset.read == null) return;
    state.cardEl.dataset.alone = "";
    splitReadRun(state.cardEl, this.cwd);
    markSoleRuns(state.cardEl.closest(".activity-summary-body"));
  }

  // A streak's line reads a parked call as waiting for approval.
  markStreakParked(state, callId, parked) {
    const call = state.streak?.calls.get(callId);
    if (!call) return;
    call.parked = parked;
    this.updateActivitySummaryLabel(state.streak);
  }

  // The open call `data` is the second half of, in a delegated/own pair
  // (docs/omnix.md 4.10), or `null`: the oldest unmatched
  // open call under the other name of the same tool (one with the
  // `mcp__omnix__` prefix, one without, so two identical own calls in one
  // batch stay two cards), still open (its result has not landed), with the
  // same input: a spawn's task, capability and cwd, compared field by field
  // so a field either side omits still matches, or a command's argv.
  twinOf(data) {
    const name = normalizeToolName(data.name);
    const b = data.input ?? {};
    return (
      this.openTwins.find((prior) => {
        if (prior.matched || prior.name === data.name || !this.pendingToolCalls.has(prior.id)) return false;
        if (normalizeToolName(prior.name) !== name) return false;
        const a = prior.input ?? {};
        if (name === "run_command") return JSON.stringify(a.command) === JSON.stringify(b.command);
        if (name === "apply_patch") return a.patch === b.patch;
        if (name === "read_file" || name === "list_dir" || name === "grep_files") {
          return (a.path ?? null) === (b.path ?? null) && (a.pattern ?? null) === (b.pattern ?? null);
        }
        return sameSpawn(a, b);
      }) ?? null
    );
  }

  // The folded chip a tool-call row (or an Agent group's own activity line)
  // shows: a path relative to the session's cwd with the absolute in
  // `title`, or a Bash-style command chip with no title at all.
  // `null` when the input carries neither.
  chipDisplay(input) {
    const raw = toolChip(input);
    if (!raw) return null;
    if (!raw.isPath) return { text: raw.text, title: null };
    return { text: relativePath(this.cwd, raw.text), title: raw.text };
  }

  // The same chip as plain text, for a channel that only ever carried a
  // string (an Agent group's `lastChip`, mirrored into `rightcol.js` over
  // `dispatchAgentGroups`'s `CustomEvent`).
  toolChipText(input) {
    const chip = this.chipDisplay(input);
    return chip ? chip.text : null;
  }

  // Fills the matching call's own card (`pushToolCard`)
  // instead of pushing a second, separate result row. `state` is the entry
  // `pendingToolCalls` held for this call (undefined for a result with no
  // matching call, which then has no card to fill and is dropped).
  // Returns whether the call failed: `is_error`, or for an exec card logged
  // before its writer carried `exit_code`, the code read out of the output,
  // so the streak's tally counts what the card shows. `result`
  // is the `tool.result` item's data. Every failed card says so in its
  // header, a red word before the duration, over the same quiet frame a
  // success has.
  fillToolCardResult(state, result, elapsedMs) {
    const isError = !!result.is_error;
    const content = result.content;
    if (!state) return isError;
    const { resultWrap, name } = state;
    // The card header's own live ticking status is done; it shows the
    // final elapsed time instead, or nothing when none was tracked.
    state.statusEl.textContent = elapsedMs != null ? formatElapsed(elapsedMs) : "";
    resultWrap.hidden = false;
    resultWrap.textContent = "";
    // A call a fork closed ("Not run" or "Outcome unknown")
    // is no failure of this session's: its header says which, its reason
    // is said once, in the tooltip, and nothing is set in mono below. One
    // that never ran claims no change; one that may have run in the shared
    // cwd keeps its diff drawn as applied.
    const closed = forkClosing(result);
    if (closed && closed !== "Interrupted") {
      state.statusEl.textContent = closed;
      state.statusEl.title = typeof content === "string" ? content : closed;
      state.statusEl.classList.add("is-failed");
      resultWrap.hidden = true;
      if (closed === "Not run" && toolCategory(name) === "write") this.unclaimDiffCard(state);
      return false;
    }
    // A call the user denied, or a Codex command it declined, never ran:
    // a muted "Denied", no red word and no output (the decision line
    // already says why), and no failure in the streak's tally.
    if (state.denied || content?.status === "declined") {
      const denied = document.createElement("span");
      denied.className = "tool-card-exit";
      denied.textContent = "Denied";
      state.statusEl.before(denied);
      state.statusEl.textContent = "";
      resultWrap.hidden = true;
      if (toolCategory(name) === "write") this.unclaimDiffCard(state);
      return false;
    }
    // A call whose CLI ended or was killed before it answered, closed by
    // `codex.rs` or `claude_code.rs`, reads as one that a turn's end cut
    // short (`settlePendingCalls`): a muted `Interrupted`, counted apart in
    // the streak, with the reason as a muted sans note. It holds for every
    // tool those CLIs run, not only commands. An `aborted` close draws no
    // note, since the header already says Interrupted and the turn's own
    // notice says it was aborted. The server's own `aborted` result
    // (`forkClosing`) reads the same for any call, and an edit it
    // cut off may never have run, so it folds as an attempted change. Both
    // are read off the `closed` field the server sets on its own closes
    // (docs/omnix.md 4.10, `tool.result`), never off the words: a tool's own error
    // saying `aborted` or a close reason is a failure.
    const harnessClosed = isError && typeof result.closed === "string";
    if (closed === "Interrupted" || harnessClosed) {
      markToolCardInterrupted(state);
      if (result.closed !== "aborted") resultWrap.appendChild(execNote(content));
      else resultWrap.hidden = true;
      state.interrupted = true;
      if (toolCategory(name) === "write") this.unclaimDiffCard(state);
      return false;
    }
    if (isExecTool(name)) {
      // Every exec-like card reads its outcome the way Codex's
      // compact exec cell does (`compact.rs:94`, "Failed (exit N)"), red,
      // before the muted duration, and shows a head and tail preview of its
      // output (`renderExecOutput`). A code on a call that did not fail (a
      // search's exit 1, no match) reads muted.
      const outcome = execOutcome(name, content, result.exit_code, isError);
      const code = outcome.code != null && outcome.code !== 0 ? `exit ${outcome.code}` : null;
      if (outcome.failed) markToolCardFailed(state, code);
      else if (code) {
        const exit = document.createElement("span");
        exit.className = "tool-card-exit";
        exit.textContent = `exit ${outcome.code}`;
        state.statusEl.before(exit);
      }
      resultWrap.appendChild(renderExecOutput(outcome.text));
      return outcome.failed;
    }
    if (isError) markToolCardFailed(state, null);
    if (isError && toolCategory(name) === "write") this.unclaimDiffCard(state);
    // Read, Grep and Glob output takes the exec cards' one treatment: head
    // and tail, the same size, ink and fold, so a streak reads as one.
    const textual = content == null || typeof content !== "object" || Array.isArray(content);
    // Omnix's own readers' objects read as the text they hold, never as
    // their fields.
    const readerText = textual ? null : ownReaderText(content);
    const preview = ((name === "Read" || name === "Grep" || name === "Glob") && textual) || readerText != null;
    const previewText = () => readerText ?? execOutcome(name, content, null, false).text;
    // A read, search or listing that worked shows what it did in
    // one muted line, Claude Code's "Read 42 lines", and keeps its output
    // behind it, built on first open, as Codex's explored rows show none; a
    // failure shows its text at once.
    const category = toolCategory(name);
    if (!isError && (category === "read" || category === "search" || category === "list")) {
      resultWrap.appendChild(
        foldedOutput(category, explorationCount(name, content, state?.input), () =>
          preview ? renderExecOutput(previewText()) : renderResultBody(content, name, this),
        ),
      );
      return false;
    }
    if (preview) {
      resultWrap.appendChild(renderExecOutput(previewText()));
      return isError;
    }
    // A delegated Edit/Write already shows its own diff (with
    // the +N/-M stat in the header, `pushToolCard`) built from the CALL's
    // own input, so a successful result repeats nothing here: no second
    // counts row, no "edited <path>" text, the header already names the
    // file and the stat. An error still needs its own text, since the diff
    // shown up top is what was ATTEMPTED, not what happened.
    // `apply_patch` gets the identical "own diff already up
    // top" treatment because its header carries the same +N/-M stat
    // (`pushToolCard`), so it joins Edit/Write here.
    const isEditLike = toolCategory(name) === "write";
    if (isEditLike && !isError) {
      resultWrap.hidden = true;
      return isError;
    }
    resultWrap.appendChild(renderResultBody(content, name, this));
    return isError;
  }

  // A write card redrawn from what its result says it wrote: a Write that
  // created its file reads "Added", a deletion its -N, a Codex change its
  // completed item's files. The card's diffs stay as the call drew them.
  refreshDiffCard(state, rows) {
    state.cardEl.querySelector(".tool-card-header-stat")?.replaceWith(totalStatChip(rows));
    const titles = state.cardEl.querySelectorAll(":scope > .tool-card-body > .tool-card-path");
    if (titles.length !== rows.length) return;
    rows.forEach((row, i) => {
      const title = fileTitle(row);
      titles[i].replaceWith(title);
      // A write over a file already there draws only its new lines; say
      // so, as its uncounted title does, so the diff never reads as half.
      if (row.kind !== "update" || !row.uncounted || !row.diff) return;
      if (title.nextElementSibling?.classList.contains("tool-card-replaced")) return;
      const note = document.createElement("p");
      note.className = "tool-card-replaced";
      note.textContent = "Replaced an existing file; its earlier lines are not shown";
      title.after(note);
    });
  }

  // A write that failed or never ran claims nothing it did not do: each
  // file title drops its verb and its +N -N for the bare path, the header
  // its total, and the proposed diff folds behind a toggle above it,
  // its lines muted once opened. The header names the
  // target the folded titles hide ("Edit src/lib.rs", "Edit 2 files"), as
  // an applied card's title names its file; a lone file's title then goes,
  // so the opened diff never names its path a second time.
  unclaimDiffCard(state) {
    state.cardEl.classList.add("not-applied");
    state.cardEl.querySelector(".tool-card-header-stat")?.remove();
    const titles = state.cardEl.querySelectorAll(":scope > .tool-card-body > .tool-card-path");
    for (const title of titles) {
      title.querySelector(".tool-card-path-stat")?.remove();
      const text = title.querySelector(".tool-card-path-text");
      if (text) text.textContent = title.dataset.path;
    }
    const body = state.cardEl.querySelector(":scope > .tool-card-body");
    if (!body || body.previousElementSibling?.classList.contains("tool-card-toggle")) return;
    const nameEl = state.cardEl.querySelector(".tool-card-name");
    if (nameEl && titles.length > 0) {
      const target = titles.length === 1 ? titles[0].dataset.path : `${titles.length} files`;
      nameEl.textContent = `${nameEl.textContent} ${target}`;
      nameEl.title = nameEl.textContent;
      nameEl.classList.add("has-target");
      if (titles.length === 1) titles[0].remove();
    }
    body.hidden = true;
    const toggle = document.createElement("button");
    toggle.type = "button";
    toggle.className = "tool-card-toggle";
    toggle.setAttribute("aria-expanded", "false");
    // The same trailing chevron as every other result toggle (Found 1 line).
    const label = document.createTextNode("Show the attempted change");
    toggle.append(label, chevronGlyph());
    toggle.addEventListener("click", () => {
      body.hidden = !body.hidden;
      toggle.setAttribute("aria-expanded", String(!body.hidden));
      label.textContent = body.hidden ? "Show the attempted change" : "Hide the attempted change";
    });
    // Above the diff it opens, so Show and Hide stay under the pointer.
    body.before(toggle);
  }

  // --- Collapsed activity summary ---

  resetConsecutive() {
    // Only the grouping changes: a call still out keeps "running", so the
    // cut-off streak keeps its spinner until that call's own result (or
    // settlePendingCalls at the turn's end) relabels it through its
    // state.streak.
    this.activityWrapper = null;
  }


  // A streak of ONE call folds behind the summary line too
  // (a summary such as "Ran a command, used a tool ›" covers one call as
  // much as six), so the wrapper is built lazily on the FIRST top-level call
  // of a streak rather than only once a sixth arrives. Each call
  // is kept, in call order, with what the summary needs of it: its kind,
  // the file a read read, the rows a write wrote, and how it ended.
  trackTopLevelToolCall(name, el, chip = null, callId = null, input = null) {
    const streak = this.activityWrapper;
    const category = toolCategory(name);
    // A command's own text says what runs; any other tool reads its word.
    const label = isExecTool(name) && chip ? chip : [toolDisplayName(name), chip].filter(Boolean).join(" ");
    const call = { category, label, tool: normalizeToolName(name), chip, outcome: callId == null ? "done" : "running" };
    if (category === "read") call.readKey = el.dataset.read ?? `call:${callId}`;
    // A folder listed twice is one folder, as a file read twice is one file.
    if (category === "list") call.listKey = fileKey(this.cwd, input?.path ?? input?.file_path ?? ".");
    if (category === "write") {
      // The same rows the files changed card will read, so both name a
      // file by the same path.
      const edit = name === "Edit" || name === "Write" ? delegatedEditRow(name, input ?? {}) : null;
      call.rows = this.patchRows(edit ?? input ?? {});
    }
    call.cardEl = el;
    streak.calls.set(callId ?? `call:${this.idlessCalls++}`, call);
    const state = callId != null ? this.pendingToolCalls.get(callId) : null;
    if (state) state.streak = streak;
    this.updateActivitySummaryLabel(streak);
  }

  // How one call of `streak` ended ("done", "failed" or "denied"), and for
  // a write that worked the rows its result wrote; relabels that streak,
  // current or not.
  settleStreakCall(streak, callId, outcome, rows = null) {
    const call = streak.calls.get(callId);
    if (!call) return;
    call.outcome = outcome;
    if (rows) call.rows = rows;
    this.updateActivitySummaryLabel(streak);
  }

  // Builds the streak's own summary line eagerly, before its first call's
  // own card is appended (`apply`'s "tool.call" case), so that card's own
  // `target` (`targetFor`) already resolves to the wrapper's body instead of
  // needing to be moved in after the fact.
  ensureActivityWrapper() {
    if (this.activityWrapper) return this.activityWrapper;
    const wrapperEl = document.createElement("div");
    wrapperEl.className = "line activity-summary";
    const summary = document.createElement("button");
    summary.type = "button";
    summary.className = "activity-summary-line";
    summary.setAttribute("aria-expanded", "false");
    const body = document.createElement("div");
    body.className = "activity-summary-body";
    body.hidden = true;
    wrapperEl.append(summary, body);
    this.appendLine(wrapperEl);
    summary.addEventListener("click", () => {
      body.hidden = !body.hidden;
      summary.setAttribute("aria-expanded", String(!body.hidden));
    });
    // `calls` is callId -> `trackTopLevelToolCall`'s record, in call order.
    this.activityWrapper = { el: wrapperEl, summaryEl: summary, bodyEl: body, calls: new Map() };
    this.lines.push({ kind: "activity-summary", el: wrapperEl });
    this.scrollToEnd();
    return this.activityWrapper;
  }

  // Worked examples: "Ran a command" (singular, not "1
  // command"), "Read 3 files, searched code" (a search carries no count of
  // its own), "Edited transcript.js" (the one file named, not "1 file"),
  // "Ran 2 commands, used a tool". While any call in the streak
  // is still running, the line instead shows a live verb and a spinner
  // (the new "running call" requirement), never the finished phrasing.
  updateActivitySummaryLabel(streak = this.activityWrapper) {
    if (!streak) return;
    const { summaryEl } = streak;
    const calls = Array.from(streak.calls.values());
    // The words sit in one span cut by an ellipsis, so a long path keeps
    // the line to one line and the chevron after it in view.
    const label = document.createElement("span");
    label.className = "activity-summary-text";
    summaryEl.replaceChildren(label, document.createTextNode(" "), chevronGlyph());
    const running = calls.filter((call) => call.outcome === "running");
    const latest = running.at(-1);
    // A denied or cancelled call its decision line names is
    // not counted here; a streak of nothing else says what was asked
    // (`askedPhrase`), never what came of it, which that line says.
    const told = calls.filter((call) => !call.recorded);
    if (running.length > 0 && !latest.parked) {
      // While ANY call in this streak is still running, the
      // line stays in normal muted ink with the spinner regardless of an
      // earlier call's own error; red is reserved for the settled state
      // below, once nothing here is still in flight. The label is the
      // latest call still out, never merely the latest to start.
      const spinner = document.createElement("span");
      spinner.className = "activity-spinner";
      spinner.setAttribute("aria-hidden", "true");
      const text = document.createElement("span");
      withCommand(text, `Running ${latest.label || "a tool"}…`, latest);
      label.append(spinner, text);
      return;
    }
    // Claude desktop's wording, one phrase per kind of call in
    // the order the streak first made it ("Read 3 files, searched code,
    // ran a command"), not Codex's bare "Explored". One rule for every
    // kind: a phrase names only calls that worked (or whose outcome is
    // unknown), so a failed patch never reads "Added notes.txt", as Codex
    // never claims a failed patch; failures and denials are counted after
    // the dot instead.
    const made = calls.filter((call) => ["done", "outcome unknown"].includes(call.outcome));
    const of = (category) => made.filter((call) => call.category === category);
    const order = Array.from(new Set(made.map((call) => call.category)));
    const reads = Array.from(new Set(of("read").map((call) => call.readKey)));
    // A line of one kind of call names its one file, by its path from the
    // session's folder, a read as a write. A line of several kinds words
    // every part in one generic register, as Claude desktop does ("Read a
    // file, searched code"), never one part named beside generic ones.
    const named = order.length === 1;
    const oneFile =
      named && reads.length === 1 && !reads[0].startsWith("call:") ? relativePath(this.cwd, reads[0]) : null;
    const writeRows = of("write").flatMap((call) => call.rows ?? []);
    const writes = mergeRowsByPath(writeRows, this.cwd);
    const phrase = {
      read: () => (oneFile ? `read ${oneFile}` : `read ${countPhrase(reads.length, "file")}`),
      // A Grep and a Glob are both searches, as Claude Code words them.
      search: () => "searched code",
      list: () => `listed ${countPhrase(new Set(of("list").map((call) => call.listKey)).size, "folder")}`,
      write: () => {
        // Files, never calls: writes that carry no rows state no count,
        // and files the streak created then deleted say so, counting the
        // files it created, never the paths a moved one passed through.
        if (writes.length === 0 && writeRows.length > 0) {
          const made = writeRows.filter((row) => row.kind === "add" && row.created);
          const files = new Set(made.map((row) => fileKey(this.cwd, row.path))).size;
          return `created and deleted ${countPhrase(files, "file")}`;
        }
        if (writes.length === 0) return "edited files";
        if (writes.length !== 1) return `edited ${countPhrase(writes.length, "file")}`;
        if (!named) return { add: "created a file", delete: "deleted a file" }[writes[0].kind] ?? "edited a file";
        // The path as the files changed card names it.
        const title = changeTitle(writes);
        return title[0].toLowerCase() + title.slice(1);
      },
      run: () => `ran ${countPhrase(of("run").length, "command")}`,
      other: () => `used ${countPhrase(of("other").length, "tool")}`,
    };
    const text = capitalize(order.map((category) => phrase[category]()).join(", "));
    if (latest?.parked) {
      // A call parked on an approval runs nothing until the person answers;
      // what already ran in the streak stays counted before it, as Claude
      // desktop's collapsed line keeps counting.
      const asked = `${latest.label || "a tool"}`;
      withCommand(label, text ? `${text} · waiting for approval: ${asked}` : `Waiting for approval: ${asked}`, latest);
      return;
    }
    // A streak of one call that failed, was denied or was cut names that
    // call, verb first, as Codex's "Failed to apply patch"; it is the one
    // line the event takes (a denial draws no decision line of its own).
    if (!text && told.length === 0 && calls.length > 0) {
      calls.forEach((call, i) => {
        if (i > 0) label.append(", ");
        const asked = askedPhrase(call, this.cwd);
        withCommand(label, i === 0 ? capitalize(asked) : asked, call);
      });
      return;
    }
    if (!text && told.length === 1 && ["failed", "denied", "interrupted"].includes(told[0].outcome)) {
      const [call] = told;
      const span = document.createElement("span");
      span.className = call.outcome === "failed" ? "activity-failed" : "activity-denied";
      withCommand(span, unsettledPhrase(call, this.cwd), call);
      label.append(span);
      return;
    }
    // Every outcome but a failure shares the denial's muted ink on purpose:
    // none of them is an error the reader must act on.
    const tallies = [
      ["failed", "activity-failed"],
      ["denied", "activity-denied"],
      ["interrupted", "activity-denied"],
      ["not run", "activity-denied"],
      ["outcome unknown", "activity-denied"],
    ]
      .map(([outcome, cls]) => [told.filter((call) => call.outcome === outcome).length, outcome, cls])
      .filter(([n]) => n > 0);
    if (text) label.append(document.createTextNode(text));
    tallies.forEach(([n, outcome, cls], i) => {
      if (text || i > 0) label.append(document.createTextNode(" · "));
      // Only the "N failed" fragment is red; the line itself stays muted.
      const span = document.createElement("span");
      span.className = cls;
      span.textContent = `${n} ${outcome}`;
      label.append(span);
    });
  }

  // The "Worked for <m>m <s>s, <n>k tokens, <n>k cached" line that closes
  // each turn ("input plus output" and a separate cached count, the same split the
  // session row's own `tokens`/`cache_read` fields keep, docs/omnix.md 4.10), a
  // centred divider with a hairline each side (style.css's `.line.
  // divider`), built from `usage`'s token fields and this turn's own
  // `turnStartedAt` (set on the turn's `user` item). `usage` is optional in
  // the contract, so a turn with none simply gets no divider.
  pushWorkedForDivider(usage) {
    this.resetConsecutive();
    if (this.turnStartedAt == null) return;
    const span = this.turnTs?.first != null ? this.turnTs.last - this.turnTs.first : 0;
    const elapsedMs = Math.max(Date.now() - this.turnStartedAt, span);
    this.turnStartedAt = null;
    // `null` when the usage item carries no input/output field at all (a
    // route whose provider reports only cost), so the line says the time
    // alone rather than a zero count nobody measured. `cache_read` is kept
    // apart, never folded into `tokens`, the same split the row itself
    // keeps.
    const inputOutput = ["input", "output"].map((k) => usage?.[k]).filter((v) => typeof v === "number");
    const tokens = inputOutput.length ? inputOutput.reduce((a, b) => a + b, 0) : null;
    const cached = typeof usage?.cache_read === "number" ? usage.cache_read : null;
    const el = document.createElement("div");
    el.className = "line divider";
    const label = document.createElement("span");
    label.textContent = formatWorkedFor(elapsedMs, tokens, cached);
    el.appendChild(label);
    this.appendLine(el);
    this.lines.push({ kind: "divider", el });
    this.scrollToEnd();
  }

  // The turn's files changed card, titled in Codex's
  // verbs (`changeTitle`, one row per file after `mergeRowsByPath`). One
  // file is its own header, as Codex titles the one file and shows its
  // diff: the header opens that diff and no row repeats it. Several files
  // sit under an "Edited N files +A -D" header that folds them, each row
  // opening its own diff. Header and rows share one height and one column
  // of glyphs, counts and chevrons. `commandPaths` are files the
  // server's `checkpoint.files` names that no patch row shows, a command's
  // writes: each gets a row reading "no diff", so the card lists every
  // file its Undo writes back.
  pushFilesChangedCard(turnRows, commandPaths = []) {
    this.resetConsecutive();
    const rows = mergeRowsByPath(turnRows, this.cwd);
    const commandRows = commandPaths.map((path) => ({
      path,
      relPath: path,
      kind: "update",
      uncounted: true,
      noDiff: true,
      diff: "",
      added: 0,
      removed: 0,
    }));
    const all = rows.concat(commandRows);
    // A turn whose every file netted out (added, then deleted) changed
    // nothing on disk, so it draws no card.
    if (all.length === 0) return;
    const el = document.createElement("div");
    el.className = "files-changed-card";
    // A command's rows carry no counts and stay out of the running totals
    // and the diff pane.
    const added = rows.reduce((n, r) => n + r.added, 0);
    const removed = rows.reduce((n, r) => n + r.removed, 0);
    this.totals = {
      files: this.totals.files + rows.length,
      added: this.totals.added + added,
      removed: this.totals.removed + removed,
    };
    this.onFilesChanged({ ...this.totals });
    const top = document.createElement("div");
    top.className = "files-changed-top";
    let header;
    let rest;
    if (all.length === 1) {
      [header, ...rest] = this.fileChangeRow(all[0], "files-changed-header", diffGlyph(), changeTitle(all));
    } else {
      header = document.createElement("button");
      header.type = "button";
      header.className = "files-changed-header";
      header.setAttribute("aria-expanded", "true");
      const title = document.createElement("span");
      title.className = "files-changed-title";
      title.textContent = changeTitle(all);
      header.append(diffGlyph(), title, totalStatChip(all, "files-changed-stat"), chevronGlyph());
      const body = document.createElement("div");
      body.className = "files-changed-body";
      header.addEventListener("click", () => {
        body.hidden = !body.hidden;
        header.setAttribute("aria-expanded", String(!body.hidden));
      });
      for (const row of all) {
        const icon = fileGlyph();
        icon.classList.add("file-icon");
        body.append(...this.fileChangeRow(row, "file-row", icon, row.relPath ?? row.path));
      }
      rest = [body];
    }
    top.append(header);
    if (this.checkpointTurn && this.checkpointFiles.length > 0) {
      // The turn's Undo sits on the header's row, and the
      // totals and chevron close that row after it, in the rows' right
      // column; a button cannot hold another, so they leave the header
      // button for a tail that toggles as the header does.
      const tail = document.createElement("span");
      tail.className = "files-changed-tail";
      tail.append(...header.querySelectorAll(":scope > .files-changed-stat, :scope > .chevron"));
      tail.addEventListener("click", () => header.click());
      this.undoCards.attach(this.checkpointTurn, el, top, this.checkpointFiles);
      top.insertBefore(tail, top.querySelector(".files-changed-error"));
      const kept = this.turnRows.get(this.checkpointTurn) ?? { raw: [], files: 0, added: 0, removed: 0 };
      this.turnRows.set(this.checkpointTurn, {
        raw: kept.raw.concat(turnRows),
        files: kept.files + rows.length,
        added: kept.added + added,
        removed: kept.removed + removed,
      });
    }
    el.append(top, ...rest);
    // The card follows the reply's words at the reply's own gap, as in
    // the Claude desktop app, with the reply's copy row after both rather than between.
    const last = this.lastLine();
    if (last?.classList.contains("assistant-actions")) last.before(el);
    else this.appendLine(el);
    this.lines.push({ kind: "files-changed", el });
    this.scrollToEnd();
  }

  // One file of a files changed card, `[row]` or `[row, its diff]`: the
  // glyph, `text` (an ellipsis cuts a long path), the file's own +N -N or,
  // when nobody counted it, its kind, then a chevron. A deleted file, or a
  // Codex change that came with no diff, has nothing to open: a plain line
  // whose chevron slot stays empty, so every count ends in one column. A
  // click shows the diff in the Review pane when the window has room for
  // it (app.js answers `omnix:open-diff-file` with `shown`), else inline,
  // never both.
  fileChangeRow(row, className, glyph, text) {
    const plain = row.kind === "delete" || !row.diff;
    const el = document.createElement(plain ? "div" : "button");
    el.className = className;
    const label = document.createElement("span");
    label.className = className === "file-row" ? "path-chip" : "files-changed-title";
    label.textContent = text;
    // A row with no counts says why on hover.
    label.title = countsKnown(row) ? row.path : `${row.path} (lines not counted)`;
    const counts = diffStatChip(row.added, row.removed, className === "file-row" ? "file-row-counts" : "files-changed-stat");
    counts.hidden = !countsKnown(row);
    el.append(glyph, label, counts);
    // A counted row whose net outcome is a delete names it too, after its
    // counts, so every row's kind word ends in the one column an uncounted
    // row's takes: the count alone reads as an edit. The Review pane words
    // the row the same way.
    if (countsKnown(row) && row.kind === "delete" && className === "file-row") el.append(kindTag(row));
    // A header's verb already says what happened; a row names its kind,
    // and a command's write says it kept no diff.
    if (!countsKnown(row) && className === "file-row") {
      if (row.noDiff) {
        const note = document.createElement("span");
        note.className = "file-row-note";
        note.textContent = "no diff";
        el.append(note);
      } else {
        el.append(kindTag(row));
      }
    }
    if (plain) {
      el.classList.add("is-static");
      const slot = document.createElement("span");
      slot.className = "chevron chevron-slot";
      slot.setAttribute("aria-hidden", "true");
      el.append(slot);
      return [el];
    }
    el.type = "button";
    el.classList.add("opens-diff");
    el.setAttribute("aria-expanded", "false");
    el.append(chevronGlyph());
    const diffEl = renderInlineDiff(row.diff);
    diffEl.hidden = true;
    el.addEventListener("click", () => {
      const detail = { path: row.path, key: row.key, shown: false };
      this.container.dispatchEvent(new CustomEvent("omnix:open-diff-file", { bubbles: true, detail }));
      if (detail.shown) return;
      diffEl.hidden = !diffEl.hidden;
      el.classList.toggle("is-open", !diffEl.hidden);
      el.setAttribute("aria-expanded", String(!diffEl.hidden));
    });
    return [el, diffEl];
  }

  // An `undo` of `turn` takes its rows out of the running totals
  // and the diff pane (`undone` true); a `redo` puts them back. The pane
  // merges only rows no undone turn holds (`getFilesChanged`), so an
  // earlier turn's row for a path comes back and a later turn's stays.
  shiftTurnRows(turn, undone) {
    const entry = this.turnRows.get(turn);
    if (!entry) return;
    const sign = undone ? -1 : 1;
    this.totals = {
      files: this.totals.files + sign * entry.files,
      added: this.totals.added + sign * entry.added,
      removed: this.totals.removed + sign * entry.removed,
    };
    for (const row of entry.raw) {
      if (undone) this.undoneRows.add(row);
      else this.undoneRows.delete(row);
    }
    this.onFilesChanged({ ...this.totals });
  }

  // One `!` line's card, the terminal's field set (`tui/
  // transcript.rs`): the command in the header, its state's word after it
  // (muted `exit 0` or `Interrupted`, red `Failed (exit N)`, `Running`),
  // and the output under the exec cards' own head and tail fold.
  pushShellCard(fields, live = false) {
    const card = document.createElement("div");
    card.className = `line tool-card shell-card is-${fields.state}`;
    card.dataset.command = fields.command;
    const header = document.createElement("div");
    header.className = "tool-card-header";
    header.appendChild(terminalGlyph());
    const name = document.createElement("span");
    name.className = "tool-card-name shell-command";
    name.textContent = `! ${fields.command}`;
    name.title = fields.command;
    header.appendChild(name);
    const word = document.createElement("span");
    word.className = fields.state === "failed" ? "tool-card-failed" : "tool-card-exit";
    word.textContent = fields.status;
    header.appendChild(word);
    card.appendChild(header);
    if (fields.state !== "running") {
      const result = document.createElement("div");
      result.className = "tool-card-result";
      result.appendChild(renderExecOutput(fields.output));
      card.appendChild(result);
    }
    if (live) transcriptAppend(this.container, card);
    else {
      this.appendLine(card);
      this.lines.push({ kind: "shell", el: card });
    }
    this.scrollToEnd();
    return card;
  }

  // A `!` line this client is running: a card in its running state, this
  // client's own and no log item, so never part of a replay; its `shell`
  // item replaces it once logged.
  showShellRunning(command) {
    this.clearShellRunning();
    this.shellRunningCard = this.pushShellCard({ command, state: "running", status: "Running…" }, true);
  }

  clearShellRunning() {
    this.shellRunningCard?.remove();
    this.shellRunningCard = null;
  }

  // A top level line: into the replay's fragment while a session's history
  // draws, else before the plugin chat slots.
  appendLine(el) {
    if (this.replayFragment) this.replayFragment.appendChild(el);
    else transcriptAppend(this.container, el);
  }

  lastLine() {
    return this.replayFragment ? this.replayFragment.lastElementChild : lastTranscriptLine(this.container);
  }

  // A session's history draws off the page and joins it in one insert,
  // then scrolls once.
  beginReplay() {
    this.replayFragment = document.createDocumentFragment();
  }

  // The page holds the last `REPLAY_GROUPS` messages (a user turn and what
  // followed it); the earlier lines wait off the page behind a "Load
  // earlier messages" button at the top.
  endReplay() {
    const fragment = this.replayFragment;
    if (!fragment) return;
    this.replayFragment = null;
    const kids = [...fragment.children];
    const cut = groupCut(kids, REPLAY_GROUPS);
    if (cut > 0) {
      this.earlierLines = kids.slice(0, cut);
      for (const el of this.earlierLines) el.remove();
      fragment.prepend(this.loadEarlierButton());
    }
    transcriptAppend(this.container, fragment);
    attachPluginItems();
    this.scrollToEnd();
  }

  loadEarlierButton() {
    const button = document.createElement("button");
    button.type = "button";
    button.className = "load-earlier";
    button.textContent = "Load earlier messages";
    button.addEventListener("click", () => this.loadEarlier(button));
    return button;
  }

  // The previous `REPLAY_GROUPS` messages go back above the first one
  // shown, and the one the user was reading stays where it was.
  loadEarlier(button) {
    const lines = this.earlierLines ?? [];
    const cut = groupCut(lines, REPLAY_GROUPS);
    const back = lines.slice(cut);
    this.earlierLines = lines.slice(0, cut);
    const c = this.container;
    c.classList.add("loading-earlier");
    try {
      const height = c.scrollHeight;
      button.after(...back);
      if (this.earlierLines.length === 0) button.remove();
      try {
        attachPluginItems();
      } finally {
        const grown = c.scrollHeight - height;
        if (grown > 0) {
          this.ownScrolls += 1;
          c.scrollTop += grown;
        }
      }
    } finally {
      c.classList.remove("loading-earlier");
    }
  }

  // `target`, when given, is an Agent group's own body element: a
  // row a group has swallowed renders inside it instead of at the top level
  // of the transcript.
  pushEl(kind, target = null) {
    const el = document.createElement("div");
    el.className = `line ${kind}`;
    if (target && target !== this.container) target.appendChild(el);
    else this.appendLine(el);
    this.scrollToEnd();
    return el;
  }

  // --- Agent groups ---

  // The group a row with this `data` belongs to: an explicit `agent` field
  // (a parent tool_call id the server may add later) wins outright; failing
  // that, the innermost still-open group on the stack, positional grouping
  // for a CLI that names no parent at all. `null` at the top level.
  resolveGroupId(data) {
    const explicit = data?.agent;
    if (explicit != null && this.agentGroups.has(explicit)) return explicit;
    if (this.agentGroupStack.length > 0) {
      return this.agentGroupStack[this.agentGroupStack.length - 1];
    }
    return null;
  }

  // The DOM node new rows append into for a resolved group id, the current
  // activity summary's own folded body once one exists at the top level
  // (so an eighth, ninth, ... call joins the fold directly rather
  // than needing to be moved in after the fact), or the transcript's own
  // container.
  targetFor(groupId) {
    if (groupId != null && this.agentGroups.has(groupId)) {
      return this.agentGroups.get(groupId).bodyEl;
    }
    if (this.activityWrapper) return this.activityWrapper.bodyEl;
    return this.container;
  }

  // `ts`: the same treatment as `pushToolCall`, the `Agent` call's
  // own logged `ts` when the server sent one, so the pill's row-count/
  // elapsed meta reads a real duration on replay instead of ~0s from two
  // `Date.now()` calls a burst of replayed items apart.
  openAgentGroup(id, input, target, ts = null) {
    this.resetConsecutive();
    const description = input.description || input.prompt || "Agent";
    const subagentType = input.subagent_type || null;
    const el = document.createElement("div");
    el.className = "line agent-group";
    const header = document.createElement("div");
    header.className = "agent-group-header";
    header.tabIndex = 0;
    header.setAttribute("role", "button");
    header.setAttribute("aria-expanded", "false");
    // A compact bordered pill: a plain dot for the icon (this app draws no
    // per-agent avatar), the description as the title, a dedicated status
    // word (Running, Done, Failed) apart from the row-count/elapsed meta, then the chevron every
    // other collapsible row here already carries.
    const icon = document.createElement("span");
    icon.className = "agent-group-icon";
    icon.setAttribute("aria-hidden", "true");
    const verb = document.createElement("span");
    verb.className = "verb";
    verb.textContent = spawnHeading(input);
    const status = document.createElement("span");
    status.className = "agent-group-status";
    const meta = document.createElement("span");
    meta.className = "agent-group-meta";
    header.append(icon, verb, status, meta, chevronGlyph());
    const body = document.createElement("div");
    body.className = "agent-group-body";
    body.hidden = true;
    el.append(header, body);
    if (target && target !== this.container) target.appendChild(el);
    else this.appendLine(el);
    this.scrollToEnd();

    const state = {
      id,
      description,
      subagentType,
      el,
      header,
      status,
      meta,
      bodyEl: body,
      startedAt: typeof ts === "number" ? ts : Date.now(),
      endedAt: null,
      rowCount: 0,
      lastVerb: null,
      lastChip: null,
      done: false,
      failed: false,
      folded: true,
      tickHandle: null,
    };
    const toggle = () => {
      state.folded = !state.folded;
      body.hidden = state.folded;
      header.setAttribute("aria-expanded", String(!state.folded));
    };
    header.addEventListener("click", toggle);
    header.addEventListener("keydown", (e) => {
      if (e.key === "Enter" || e.key === " ") {
        e.preventDefault();
        toggle();
      }
    });

    this.agentGroups.set(id, state);
    this.agentGroupStack.push(id);
    this.lines.push({ kind: "agent-group", el });
    this.renderAgentGroupMeta(state);
    state.tickHandle = setInterval(() => this.renderAgentGroupMeta(state), 1000);
    this.dispatchAgentGroups();
  }

  // Every row a group swallows updates its own row count and its last
  // verb/chip (the Background tasks card's own "activity" line, docs/
  // omnix.md 4.16); a row at the top level (`groupId` null) touches nothing.
  recordGroupActivity(groupId, verb, chip) {
    if (groupId == null) return;
    const state = this.agentGroups.get(groupId);
    if (!state) return;
    state.rowCount += 1;
    state.lastVerb = verb;
    state.lastChip = chip;
    this.renderAgentGroupMeta(state);
    this.dispatchAgentGroups();
  }

  renderAgentGroupMeta(state) {
    // "N rows" dropped, meaningless for a subagent card, a
    // reader has no baseline for whether 3 or 30 is a lot. `rowCount` itself
    // is kept on `state` (untouched above), since `dispatchAgentGroups` still
    // reports it to `rightcol.js`'s own Background tasks chip; only this
    // card's own meta text drops it.
    state.meta.textContent = formatElapsed((state.endedAt ?? Date.now()) - state.startedAt);
    // Codex's own three words, not this app's usual "Allowed"/
    // "Denied" vocabulary.
    state.status.textContent = state.interrupted
      ? "Interrupted"
      : state.failed
        ? "Failed"
        : state.done
          ? "Done"
          : "Running";
  }

  // `isError`: the closing `tool.result`'s own field (docs/omnix.md 4.10), so the
  // pill's status word reads "Failed" rather than "Done" for a child that
  // actually errored.
  // `interrupted`: a Stop ended the turn with the child still running
  // (`interruptOpenAgentGroups`); the card reads "Interrupted", never red.
  closeAgentGroup(id, resultText, isError = false, ts = null, interrupted = false) {
    const state = this.agentGroups.get(id);
    if (!state) return;
    state.done = true;
    state.interrupted = interrupted;
    state.failed = isError && !interrupted;
    state.endedAt = typeof ts === "number" ? ts : Date.now();
    if (state.tickHandle) {
      clearInterval(state.tickHandle);
      state.tickHandle = null;
    }
    state.el.classList.add("is-done");
    if (state.failed) state.el.classList.add("is-failed");
    this.renderAgentGroupMeta(state);
    this.agentGroupStack = this.agentGroupStack.filter((gid) => gid !== id);
    this.dispatchAgentGroups();
  }

  // An agent group a Stop cut off reads "Interrupted", in quiet
  // ink: the user stopped it, nothing failed. The server closes a delegated
  // call its killed CLI left open with an `aborted` result (`forkClosing`);
  // any tool card still open at `turn.done` settles in `settlePendingCalls`,
  // the one settle path for cards, which runs just before this. Drawn from
  // log items, so a replay reads the same.
  interruptOpenAgentGroups(ts) {
    for (const [id, group] of Array.from(this.agentGroups)) {
      if (!group.done) this.closeAgentGroup(id, "", false, ts, true);
    }
  }

  // Notifies `rightcol.js` of every open or recently closed group (a
  // CustomEvent bus, the same shape `rightcol.js`'s own `omnix:background-
  // tasks` chip count already uses, since `app.js` builds `Transcript` and
  // `RightColumn` separately and neither holds a reference to the other).
  dispatchAgentGroups() {
    const groups = Array.from(this.agentGroups.values()).map((s) => ({
      id: s.id,
      description: s.description,
      subagentType: s.subagentType,
      startedAt: s.startedAt,
      endedAt: s.endedAt,
      rowCount: s.rowCount,
      lastVerb: s.lastVerb,
      lastChip: s.lastChip,
      done: s.done,
    }));
    document.dispatchEvent(new CustomEvent("omnix:agent-groups", { detail: { groups } }));
  }

  // Called right after `appendChild`. Setting `scrollTop` at once would
  // run before the browser had laid the new line out
  // (worst with a replayed session, whose items land back to back with no
  // pause between them, or an approval card's own reflow), leaving the
  // transcript at 0 with the newest line below the fold. The scroll
  // waits for the next frame, where reading `scrollHeight` lays out
  // whatever landed before it. One pending frame however
  // many lines land before it (a replay of N items would otherwise queue 2N
  // callbacks); a user who scrolled up to reread something keeps that
  // position instead of being pulled back down.
  scrollToEnd() {
    if (!this.pinnedToBottom || this.scrollQueued) return;
    this.scrollQueued = true;
    requestAnimationFrame(() => {
      this.scrollQueued = false;
      if (this.pinnedToBottom) this.scrollToEndNow();
    });
  }
}

// Assistant prose (spec section 4): a small in-house CommonMark subset, no
// markdown library, producing real block elements (<p>, <ul>/<ol>/<li>,
// <h1>-<h3>, <pre><code>, <code>, <a>, <em>, <strong>, <blockquote>, <hr>,
// <table>), never <div class="heading">/<span> stand-ins. `parseMarkdownBlocks`
// splits the accumulated text into block descriptors; `renderMarkdownBlock`
// turns one descriptor into its element. Kept as two steps (rather than one
// parse-and-render pass) so `appendPartial` can diff the block *list*
// between deltas and only ever touch the last block's DOM node.

// A line that starts a new block, so an in-progress paragraph knows where to
// stop swallowing lines.
function isMarkdownBlockStart(line) {
  return (
    /^```/.test(line.trim()) ||
    /^(#{1,6})\s+/.test(line) ||
    /^(-{3,}|\*{3,}|_{3,})\s*$/.test(line.trim()) ||
    /^>\s?/.test(line) ||
    /^\s*[-*]\s+/.test(line) ||
    /^\s*\d+[.)]\s+/.test(line)
  );
}

function splitTableRow(line) {
  const trimmed = line.trim().replace(/^\|/, "").replace(/\|$/, "");
  return trimmed.split("|").map((cell) => cell.trim());
}

function isTableSeparator(line) {
  const trimmed = line.trim();
  return trimmed.includes("-") && /^[\s|:-]+$/.test(trimmed);
}

export function parseMarkdownBlocks(text) {
  return scanMarkdownBlocks(text.split("\n")).blocks;
}

// How many messages a replayed session puts on the page at once, and the
// index in `lines` (top level elements) where the last `groups` messages
// start, a message being a user turn and every line after it; 0 when
// there are no more than that.
export const REPLAY_GROUPS = 50;
function groupCut(lines, groups) {
  let seen = 0;
  for (let i = lines.length - 1; i >= 0; i -= 1) {
    if (lines[i].classList?.contains("user-turn") && ++seen === groups) {
      for (let j = i - 1; j >= 0; j -= 1) if (lines[j].classList?.contains("user-turn")) return i;
      return 0;
    }
  }
  return 0;
}

// Parse calls and lines read, for dev/perf_ui.mjs and the streaming test.
export const markdownScans = { calls: 0, lines: 0 };

// The streaming flush's floor and cap (`schedulePartial`), and the
// characters that can change how text parses; a chunk with none of them,
// mid line, is drawn as plain text until the next real parse.
const FRAME_MS = 16;
const PARTIAL_GAP_CAP_MS = 250;
const MARKDOWN_CHAR = /[`*_#|>[\]()\n-]/;
// A line whose first characters may yet open a list, a quote, a heading,
// a table or a fence: "Intro\n2" then ". Step" is a list, never prose.
const LINE_START_MARK = /^\s*[\d\-*+>#|`]/;

// Finished messages only, never a streaming tail: a session opened again
// parses each reply from here, the oldest of 500 dropped first.
const FINISHED_CACHE = new Map();
const FINISHED_CACHE_SIZE = 500;
function finishedBlocks(text, lines) {
  const hit = FINISHED_CACHE.get(text);
  if (hit) {
    FINISHED_CACHE.delete(text);
    FINISHED_CACHE.set(text, hit);
    return hit;
  }
  const parsed = scanMarkdownBlocks(lines);
  FINISHED_CACHE.set(text, parsed);
  if (FINISHED_CACHE.size > FINISHED_CACHE_SIZE) FINISHED_CACHE.delete(FINISHED_CACHE.keys().next().value);
  return parsed;
}

// The parser proper: `ends[k]` is the line index block k stopped at, the
// line that ended it when one did. Nothing carries from one block to the
// next but the line index, so parsing from any `ends[k]` gives the same
// later blocks.
function scanMarkdownBlocks(lines) {
  markdownScans.calls += 1;
  markdownScans.lines += lines.length;
  const blocks = [];
  const ends = [];
  let i = 0;
  while (i < lines.length) {
    if (blocks.length > ends.length) ends.push(i);
    const line = lines[i];
    if (line.trim() === "") {
      i += 1;
      continue;
    }
    const fence = /^```(\S*)\s*$/.exec(line.trim());
    if (fence) {
      const body = [];
      i += 1;
      let closed = false;
      while (i < lines.length) {
        if (lines[i].trim() === "```") {
          closed = true;
          i += 1;
          break;
        }
        body.push(lines[i]);
        i += 1;
      }
      blocks.push({ type: "code", lang: fence[1] || "", code: body.join("\n"), closed });
      continue;
    }
    const heading = /^(#{1,6})\s+(.*)$/.exec(line);
    if (heading) {
      blocks.push({ type: "heading", level: heading[1].length, text: heading[2] });
      i += 1;
      continue;
    }
    if (/^(-{3,}|\*{3,}|_{3,})\s*$/.test(line.trim())) {
      blocks.push({ type: "hr" });
      i += 1;
      continue;
    }
    if (/^>\s?/.test(line)) {
      const body = [];
      while (i < lines.length && /^>\s?/.test(lines[i])) {
        body.push(lines[i].replace(/^>\s?/, ""));
        i += 1;
      }
      blocks.push({ type: "blockquote", text: body.join("\n") });
      continue;
    }
    if (line.includes("|") && i + 1 < lines.length && isTableSeparator(lines[i + 1])) {
      const header = splitTableRow(line);
      i += 2;
      const rows = [];
      while (i < lines.length && lines[i].includes("|") && lines[i].trim() !== "") {
        rows.push(splitTableRow(lines[i]));
        i += 1;
      }
      blocks.push({ type: "table", header, rows });
      continue;
    }
    const bulletMatch = /^\s*[-*]\s+(.*)$/.exec(line);
    const numberedMatch = /^\s*\d+[.)]\s+(.*)$/.exec(line);
    if (bulletMatch || numberedMatch) {
      const ordered = !bulletMatch;
      const items = [];
      while (i < lines.length) {
        const bm = /^\s*[-*]\s+(.*)$/.exec(lines[i]);
        const nm = /^\s*\d+[.)]\s+(.*)$/.exec(lines[i]);
        const m = ordered ? nm : bm;
        if (!m) break;
        items.push(m[1]);
        i += 1;
      }
      blocks.push({ type: ordered ? "ol" : "ul", items });
      continue;
    }
    const body = [line];
    i += 1;
    while (i < lines.length && lines[i].trim() !== "" && !isMarkdownBlockStart(lines[i])) {
      body.push(lines[i]);
      i += 1;
    }
    blocks.push({ type: "p", text: body.join("\n") });
  }
  if (blocks.length > ends.length) ends.push(i);
  return { blocks, ends };
}

// One block descriptor to one real element. Every text-bearing block runs
// its raw text through `renderInlineMarks`, which escapes HTML first so
// nothing in a message's own text is ever parsed as markup. `streaming`
// draws a still open code fence as plain text, highlighted once it closes.
export function renderMarkdownBlock(block, streaming = false) {
  switch (block.type) {
    case "heading": {
      // H1 17px/600, H2 and H3+ both 15px/600, not a
      // bigger H1..H6 ramp; the CSS class carries the size,
      // the tag itself stays semantic.
      const tag = block.level === 1 ? "h1" : block.level === 2 ? "h2" : "h3";
      const el = document.createElement(tag);
      el.className = `md-h md-h${Math.min(block.level, 3)}`;
      el.innerHTML = renderInlineMarks(block.text);
      return el;
    }
    case "hr":
      return document.createElement("hr");
    case "blockquote": {
      const el = document.createElement("blockquote");
      el.className = "md-blockquote";
      for (const line of block.text.split("\n")) {
        const p = document.createElement("p");
        p.innerHTML = renderInlineMarks(line);
        el.appendChild(p);
      }
      return el;
    }
    case "ul":
    case "ol": {
      const el = document.createElement(block.type);
      el.className = "md-list";
      for (const item of block.items) {
        const li = document.createElement("li");
        li.innerHTML = renderInlineMarks(item);
        el.appendChild(li);
      }
      return el;
    }
    case "table":
      return renderMarkdownTable(block);
    case "code":
      return renderCodeBlock(block.lang, block.code, streaming && !block.closed);
    case "p":
    default: {
      const el = document.createElement("p");
      el.className = "md-p";
      el.innerHTML = block.text
        .split("\n")
        .map((line) => renderInlineMarks(line))
        .join("<br>");
      return el;
    }
  }
}

function renderMarkdownTable(block) {
  const table = document.createElement("table");
  table.className = "md-table";
  const thead = document.createElement("thead");
  const headRow = document.createElement("tr");
  for (const cell of block.header) {
    const th = document.createElement("th");
    th.innerHTML = renderInlineMarks(cell);
    headRow.appendChild(th);
  }
  thead.appendChild(headRow);
  const tbody = document.createElement("tbody");
  for (const row of block.rows) {
    const tr = document.createElement("tr");
    for (const cell of row) {
      const td = document.createElement("td");
      td.innerHTML = renderInlineMarks(cell ?? "");
      tr.appendChild(td);
    }
    tbody.appendChild(tr);
  }
  table.append(thead, tbody);
  return table;
}

// Inline marks over one already-block-parsed line: escaped first so none of
// a message's own text is read as HTML, then `**bold**`, `_italic_`/
// `*italic*`, `` `code` `` and `[text](url)` in that order (bold before
// italic so `**x**` never partially matches as `*` italic first). A link
// renders with no `href` at all, only `data-href`, so it can never
// navigate the webview itself; the transcript's own delegated click
// listener (constructor) is what actually opens it.
// The items that end a streaming reply (held mod rows land
// before them).
const REPLY_ENDS = new Set(["assistant", "tool.call", "tool.result", "reasoning", "turn.done", "error", "user", "fork"]);

export function renderInlineMarks(line) {
  let escaped = line
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;");
  // A code span is set aside first, so no mark inside it applies
  // (`client::ensure_server` keeps its underscores), and an underscore
  // inside a word is never emphasis (the docs page
  // this renderer draws too).
  const codes = [];
  escaped = escaped.replace(/`([^`]+)`/g, (_, code) => {
    codes.push(code);
    return `\u0000${codes.length - 1}\u0000`;
  });
  // A link: `[text](url)`, `[text](<url>)` or `[text](url "title")`, the
  // title dropped. The server reads a press's address by the same rule
  // (`mods::ui::markdown_links`, its twin): change both or neither. Read
  // before emphasis, its address set aside, so a `_` or `*` in it stays.
  const hrefs = [];
  escaped = escaped.replace(
    /\[([^\]]+)\]\((?:&lt;(https?:\/\/[^\s\u0000]+?)&gt;|(https?:\/\/[^\s)\u0000]+))(?:\s+"[^"]*")?\)/g,
    (_, text, angled, plain) => {
      hrefs.push((angled ?? plain).replace(/"/g, "&quot;"));
      return `<a href="#" data-href="\u0001${hrefs.length - 1}\u0001">${text}</a>`;
    },
  );
  escaped = escaped.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
  escaped = escaped.replace(/(?:\*([^*]+)\*|(?<![\p{L}\p{N}_])_([^_]+)_(?![\p{L}\p{N}_]))/gu, (_, a, b) => `<em>${a ?? b}</em>`);
  escaped = escaped.replace(/\u0001(\d+)\u0001/g, (_, i) => hrefs[Number(i)]);
  return escaped.replace(/\u0000(\d+)\u0000/g, (_, i) => `<code class="md-code-inline">${codes[Number(i)]}</code>`);
}

// A code block's header strip (fence language, always visible copy
// button), a scrollable mono body, and a tiny hand-written highlighter:
// three regex passes (comment, string, keyword), never a library.
function renderCodeBlock(lang, code, plain = false) {
  const wrap = document.createElement("div");
  wrap.className = "code-block";
  const header = document.createElement("div");
  header.className = "code-block-header";
  const langEl = document.createElement("span");
  langEl.className = "code-block-lang";
  langEl.textContent = lang || "text";
  const copy = actionButton("copy", "Copy code", () => {
    navigator.clipboard?.writeText(code).catch(() => {});
  });
  copy.className = "code-block-copy";
  header.append(langEl, copy);
  const body = document.createElement("div");
  body.className = "code-block-body";
  const pre = document.createElement("pre");
  const codeEl = document.createElement("code");
  if (plain) codeEl.textContent = code;
  else codeEl.innerHTML = highlightCode(code, lang);
  pre.appendChild(codeEl);
  body.appendChild(pre);
  wrap.append(header, body);
  return wrap;
}

// A tiny hand-written highlighter, three passes over already-escaped text: a
// line comment (`#`/`//`), a quoted string, then a short, shared keyword
// list. Order matters: comments and strings are masked out first so a
// keyword inside either is never re-highlighted. There is no tokenizer
// here, just regexes, on purpose, to keep it small.
const HIGHLIGHT_KEYWORDS =
  /\b(function|return|const|let|var|if|else|for|while|import|export|from|class|new|async|await|try|catch|def|fn|pub|struct|impl|match|use|mod|self|True|False|None|null|true|false)\b/g;

function highlightCode(code, lang) {
  const escaped = code.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
  const lines = escaped.split("\n").map((line) => highlightLine(line, lang));
  return lines.join("\n");
}

function highlightLine(line, lang) {
  const commentToken = lang === "python" || lang === "py" ? "#" : "//";
  const parts = [];
  let rest = line;
  // Strings first (so a `//` inside one is not read as a comment), then a
  // line comment consumes everything after it, then keywords over whatever
  // plain text is left between the two.
  const stringRe = /("(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*')/g;
  let lastIndex = 0;
  let match;
  while ((match = stringRe.exec(rest))) {
    parts.push({ text: rest.slice(lastIndex, match.index), plain: true });
    parts.push({ text: match[0], cls: "tok-string" });
    lastIndex = match.index + match[0].length;
  }
  parts.push({ text: rest.slice(lastIndex), plain: true });
  return parts
    .map((part) => {
      if (!part.plain) return `<span class="${part.cls}">${part.text}</span>`;
      const idx = part.text.indexOf(commentToken);
      if (idx !== -1) {
        const before = highlightKeywordsAndVars(part.text.slice(0, idx));
        const comment = part.text.slice(idx);
        return `${before}<span class="tok-comment">${comment}</span>`;
      }
      return highlightKeywordsAndVars(part.text);
    })
    .join("");
}

function highlightKeywordsAndVars(text) {
  return text
    .replace(HIGHLIGHT_KEYWORDS, '<span class="tok-keyword">$1</span>')
    .replace(/\$[A-Za-z_][A-Za-z0-9_]*/g, (m) => `<span class="tok-var">${m}</span>`);
}

// Spec section 4: a link opens through the Tauri shell, never in-webview.
// This app registers no opener plugin (`popovers.js`'s own "Get help"
// row notes the same gap), so `window.__TAURI__?.shell?.open` is tried
// first in case one is present, and a plain new-tab window (the OS's own default
// handler in a Tauri webview) is the fallback rather than navigating the
// transcript's own window away from the session.
export function openExternalLink(href) {
  const shellOpen = window.__TAURI__?.shell?.open;
  if (typeof shellOpen === "function") {
    shellOpen(href).catch(() => {
      window.open(href, "_blank", "noopener");
    });
    return;
  }
  window.open(href, "_blank", "noopener");
}

function actionButton(name, label, onClick, tooltip = label) {
  const b = document.createElement("button");
  b.type = "button";
  b.setAttribute("aria-label", label);
  b.title = tooltip;
  b.addEventListener("click", onClick);
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("width", "14");
  svg.setAttribute("height", "14");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.3");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  const paths = {
    copy: '<rect x="6" y="6" width="7" height="7" rx="1"/><path d="M10 6V3.5a1 1 0 0 0-1-1H3.5a1 1 0 0 0-1 1V9a1 1 0 0 0 1 1H6"/>',
    share: '<path d="M8 10V3M5 6l3-3 3 3M3 9v3.5a1 1 0 0 0 1 1h8a1 1 0 0 0 1-1V9"/>',
    fork: '<circle cx="4.5" cy="3.25" r="1.75"/><circle cx="4.5" cy="12.75" r="1.75"/><circle cx="11.5" cy="3.25" r="1.75"/><path d="M4.5 5v6M11.5 5c0 3.25-7 2.75-7 6"/>',
  };
  svg.innerHTML = paths[name] ?? "";
  b.appendChild(svg);
  return b;
}

// The `spawn_agent` tool call reaches the transcript
// under two names for the same action: the claude_code CLI's own delegated
// report of the MCP tool it called, `mcp__omnix__spawn_agent`
// (docs/omnix.md 4.10), and Omnix's own log of the
// `spawn_agent` connector op the bridge then actually ran (`docs/omnix.md`
// 4.16). Stripping the MCP prefix here folds both onto the same display
// name, so the dedup check below (`twinOf`) can compare them as one
// call rather than two. `run_command` is bridged the same way, so
// one failed command is one card and one failure in the streak's tally.
// So are the patch tool and the three readers, so a bridged patch
// is one Edit card and bridged reads sit side by side to merge.
const TWINNED_TOOLS = new Set(["spawn_agent", "run_command", "apply_patch", "read_file", "list_dir", "grep_files"]);

// Omnix's own tools whose result is an object (docs/omnix.md 4.10's `tool.result`
// row). A server from before the log kept it whole wrote the object's JSON
// text instead; it is read back as the object.
const OBJECT_RESULT_TOOLS = new Set(["apply_patch", "read_file", "list_dir", "grep_files"]);

function withObjectContent(name, data, input = null) {
  const text = data.content;
  if (!OBJECT_RESULT_TOOLS.has(normalizeToolName(name)) || typeof text !== "string" || !text.startsWith("{")) {
    return data;
  }
  try {
    const content = JSON.parse(text);
    if (!content || typeof content !== "object" || Array.isArray(content)) return data;
    // The cap cuts a read's long `content` in place when the object's
    // other fields fit (`truncate_object`), so the text still parses; the
    // card then counts `total_lines`.
    return { ...data, content: cutInPlace(content, input) ? { ...content, capped: true } : content };
  } catch {
    const content = cappedReaderObject(text);
    return content ? { ...data, content } : data;
  }
}

// A read the cap cut in place holds a banner line whose counts agree with
// the read: the lines it kept plus those it dropped are the lines it
// covered, one more when the cut fell inside one line and both halves
// show, one fewer when the slice ended on a blank line (read_file joins
// its lines with "\n" and the cap's `lines()` loses the empty last one),
// and the text it kept is shorter than the original size. A file that
// only holds such a line (a saved tool log, a fixture) fails that sum
// unless its own banner says it dropped a line or two, where
// `total_lines` counts the same lines anyway.
function cutInPlace(content, input) {
  const text = content.content;
  if (typeof text !== "string" || !Number.isFinite(content.total_lines)) return false;
  const lines = text.split("\n");
  if (lines.at(-1) === "") lines.pop();
  const banner = lines.map((line) => TRUNCATION_BANNER.exec(line)).find(Boolean);
  if (!banner) return false;
  const sum = lines.length - 1 + Number(banner[2]);
  return Math.abs(sum - readCovered(content, input)) <= 1 && Number(banner[1]) > new TextEncoder().encode(text).length;
}

// The file lines a read covered: from its offset to the end of the file,
// or to its limit. The limit counts only as a whole number, as read_file's
// `as_u64` reads it; a float or negative limit reads the rest of the file.
// One edge is accepted: JSON.parse reads a limit sent as `5.0` as the
// integer 5, which read_file ignored, so a capped read with such a limit
// fails the capped check and its card counts the kept lines instead.
function readCovered(content, input) {
  const whole = Math.max(0, content.total_lines - (content.offset ?? 0));
  const limit = input?.limit;
  return Number.isInteger(limit) && limit >= 0 ? Math.min(whole, limit) : whole;
}

// A reader's object the output cap cut whole, when its long strings could
// not be cut in place (`withObjectContent` reads that case), is logged as
// its cut JSON text (docs/omnix.md 4.10): one line of `{"content":"…`,
// `{"entries":[…` or `{"matches":[…`, the truncation banner on its own
// line, then the line's tail. It reads back as the object it was, marked
// `capped`, its text unescaped around the cut so the card never shows
// JSON. A read's banner then counts the file lines lost, from the
// `total_lines` its tail keeps; a listing's or search's lost items cannot
// be counted, so a lone `…` marks the cut and the card claims no count.
// `null` for any other text.
function cappedReaderObject(text) {
  const lines = text.split("\n");
  const at = lines.findIndex((line) => TRUNCATION_BANNER.test(line));
  if (at !== 1 || lines.length !== 3) return null;
  const [head, banner, tail] = lines;
  const key = /^\{"(content|entries|matches)":/.exec(head)?.[1];
  if (!key) return null;
  const body = head.slice(key.length + 4);
  if (key !== "content") {
    const items = (part) => Array.from(part.matchAll(/"((?:[^"\\]|\\.)*)"/g), (m) => jsonString(m[1], 0));
    // The tail may open inside an item; everything up to its first
    // separator is that item's lost head.
    const tailItems = tail.startsWith(",") ? tail.slice(1) : tail.slice(Math.max(0, tail.indexOf('",') + 2));
    const partial = /"((?:[^"\\]|\\.)*)$/.exec(body.replace(/"((?:[^"\\]|\\.)*)"/g, ""))?.[1];
    const kept = [...items(body), ...(partial ? [jsonString(partial, -1)] : []), "…", ...items(tailItems)];
    return { [key]: kept.filter((item) => item !== ""), capped: true };
  }
  // The content string ends at the tail's first unescaped quote whose rest
  // reads as the object's other fields.
  for (let q = 0; q < tail.length; q++) {
    if (tail[q] === "\\") {
      q++;
      continue;
    }
    if (tail[q] !== '"') continue;
    const rest = tail.slice(q + 1);
    let fields = null;
    try {
      fields = rest === "}" ? {} : rest.startsWith(",") ? JSON.parse(`{${rest.slice(1)}`) : null;
    } catch {
      fields = null;
    }
    if (!fields) continue;
    const headText = jsonString(body.slice(1), -1);
    const tailText = jsonString(tail.slice(0, q), 1);
    const total = Number.isFinite(fields.total_lines) ? fields.total_lines - (fields.offset ?? 0) : null;
    const shown = headText.split("\n").length + tailText.split("\n").length;
    const cut = total == null ? banner : banner.replace(/\d+ lines dropped/, `${Math.max(0, total - shown)} lines dropped`);
    return { ...fields, content: `${headText}\n${cut}\n${tailText}`, capped: true };
  }
  return null;
}

// A JSON string's body cut at one end, unescaped: up to six characters are
// trimmed from the cut end (`-1` its end, `1` its start, `0` neither) until
// what is left parses, so a cut inside an escape loses only that escape.
function jsonString(fragment, cutEnd) {
  for (let trim = 0; trim <= 6; trim++) {
    const part =
      cutEnd < 0 ? fragment.slice(0, fragment.length - trim) : cutEnd > 0 ? fragment.slice(trim) : fragment;
    try {
      return JSON.parse(`"${part}"`);
    } catch {
      if (cutEnd === 0) break;
    }
  }
  return "";
}

function normalizeToolName(name) {
  const bare = name?.startsWith("mcp__omnix__") ? name.slice("mcp__omnix__".length) : name;
  return TWINNED_TOOLS.has(bare) ? bare : name;
}

// The fields `spawn_agent {task, subagent_type?, capability?, cwd?,
// background?}` (docs/omnix.md 4.10, "Child agents") actually carries, laid out as
// labelled rows instead of the generic pretty-printed JSON every other tool
// call's unfolded body shows (the spawn_agent card shows
// readable fields, not raw JSON). The agent type leads, as Claude Code heads
// its Agent row with it, and Claude Code's own field names (`prompt`,
// `run_in_background`), which the tool also takes, read the same.
export function spawnAgentFields(input) {
  const rows = [];
  if (input?.subagent_type) rows.push(["Agent", input.subagent_type]);
  const task = input?.task ?? input?.prompt;
  if (task) rows.push(["Task", task]);
  if (input?.capability) rows.push(["Capability", input.capability]);
  if (input?.cwd) rows.push(["Directory", input.cwd]);
  const background = input?.background ?? input?.run_in_background;
  if (background != null) rows.push(["Runs", background ? "in the background" : "until it answers"]);
  return rows.length ? rows : genericFields(input);
}

// A `turn.stalled` item's line: `No output for 60 min`, minutes floored,
// or `No output for 45 s` under a minute (the terminal's `stalled_text`).
export function stalledText(secs) {
  const n = Number.isFinite(secs) ? Math.max(0, Math.floor(secs)) : 0;
  return n < 60 ? `No output for ${n} s` : `No output for ${Math.floor(n / 60)} min`;
}

// A `turn.guard` item's line, as the terminal words it: percent rounded,
// tokens as the turn counted them, or said not counted yet when the item
// carries null (a CLI sends its usage once, at the end).
export function guardText(data) {
  const pct = (v) => `${Math.round(Number(v) || 0)}%`;
  const head = `Quota moved from ${pct(data?.from)} to ${pct(data?.to)} on ${data?.provider ?? "the provider"}`;
  if (!Number.isFinite(data?.tokens_in_window)) return `${head}, the turn's tokens not counted yet`;
  return `${head} while this turn used ${Math.max(0, Math.floor(data.tokens_in_window))} tokens`;
}

// The `session` item's agent note (docs/omnix.md 4.10, "Child agents") as its
// sentences, one per line; empty when there is none.
export function agentNoteLines(data) {
  return (data?.agent?.note ?? "").split("\n").filter((line) => line.trim());
}

// A spawn's heading, as Claude Code heads a subagent row: its type, then
// its description in parentheses, `reviewer(Review the diff)`, `Agent(...)`
// for an untyped call. A call with no description (a log written without one, a hook's
// input) shows its task's first line, cut to 60 characters with an
// ellipsis, the server's own `session_title` rule. One heading for the own
// loop's card, a delegated Agent group and the approval card.
export function spawnHeading(input) {
  const task = input?.task || input?.prompt || "";
  const line = Array.from(task.split("\n")[0].trim());
  const cut = line.length > 60 ? `${line.slice(0, 60).join("")}…` : line.join("");
  return `${input?.subagent_type || "Agent"}(${input?.description || cut})`;
}

// Whether two spawn inputs name the same call, in either harness's field
// names: the pair a claude_code route logs for one bridge spawn.
export function sameSpawn(a = {}, b = {}) {
  const same = (x, y) => (x ?? null) === (y ?? null);
  return (
    same(a.task ?? a.prompt, b.task ?? b.prompt) &&
    same(a.subagent_type, b.subagent_type) &&
    same(a.description, b.description) &&
    same(a.capability, b.capability) &&
    same(a.cwd, b.cwd)
  );
}

// Every tool card body is a readable field, never
// `JSON.stringify`. Read/Grep/Glob each get their own small set of labelled
// rows (path, pattern, line range); anything without a dedicated shape falls
// back to `genericFields`, still labelled rows, not a JSON blob. A delegated
// Agent call never gets a card: it opens a group (`openAgentGroup`).
function readableToolFields(name, input, cwd) {
  const rows = [];
  const rawPath = input?.path ?? input?.file_path ?? input?.notebook_path;
  if (rawPath) rows.push(["Path", relativePath(cwd, rawPath)]);
  if (input?.pattern) rows.push(["Pattern", input.pattern]);
  if (input?.offset != null) rows.push(["From line", String(input.offset)]);
  if (input?.limit != null) rows.push(["Lines", String(input.limit)]);
  return rows.length ? rows : genericFields(input);
}

// A labelled `<dl>` of rows, shared by every tool card body kind (the
// spawn_agent fields, the Read/Grep/Glob/Agent fields, and the generic
// key-value fallback below): one shared style instead of a JSON dump.
export function fieldList(rows) {
  const dl = document.createElement("dl");
  dl.className = "tool-fields";
  for (const [label, value] of rows) {
    const dt = document.createElement("dt");
    dt.textContent = label;
    const dd = document.createElement("dd");
    dd.textContent = value;
    dl.append(dt, dd);
  }
  return dl;
}

// An unknown tool's input is rendered as one row per top
// level key, each value flattened to plain text (`fieldValueText`), instead
// of `JSON.stringify`. An input that is not an object at all (rare, but the
// contract does not forbid it) becomes a single "value" row.
function genericFields(input) {
  if (input == null) return [["input", "(none)"]];
  if (typeof input !== "object") return [["value", String(input)]];
  const rows = Object.entries(input).map(([key, value]) => [key, fieldValueText(value)]);
  return rows.length ? rows : [["input", "(none)"]];
}

function fieldValueText(value) {
  if (value == null) return "";
  if (typeof value === "string") return value;
  if (typeof value === "number" || typeof value === "boolean") return String(value);
  if (Array.isArray(value)) return value.map(fieldValueText).join(", ");
  return Object.entries(value)
    .map(([k, v]) => `${k}: ${fieldValueText(v)}`)
    .join(", ");
}

// `spawn_agent`'s own result shape (docs/omnix.md 4.10's "Child
// agents"), `{child_id, text}`, read as "Started agent <child_id>" with the
// same clickable session-select link `pushAgentDone`'s "View transcript"
// button already dispatches (`omnix:select-session`), instead of the raw
// `{"child_id":"...","text":null}` JSON a plain `JSON.stringify` would dump.
function renderSpawnAgentResult(content, transcript) {
  const row = document.createElement("div");
  row.className = "tool-result-spawn";
  const childId = content.child_id ?? content.child ?? null;
  const verb = document.createElement("span");
  verb.textContent = "Started agent";
  row.appendChild(verb);
  if (childId) {
    const link = document.createElement("button");
    link.type = "button";
    link.className = "agent-link";
    link.textContent = childId;
    link.addEventListener("click", () => {
      transcript.container.dispatchEvent(
        new CustomEvent("omnix:select-session", { bubbles: true, detail: { id: childId } }),
      );
    });
    row.appendChild(link);
  }
  const extra = Object.entries(content).filter(([key, value]) => key !== "child_id" && key !== "child" && value != null);
  if (extra.length > 0) {
    row.appendChild(fieldList(extra.map(([key, value]) => [key, fieldValueText(value)])));
  }
  return row;
}

// The expanded card's own output area, mono muted ink, its own
// scroll region capped at ~600px, a thin scrollbar (CSS), pinned to the tail
// so a long result opens already showing its end rather than its start.
// Read/Grep/Glob (header, path or pattern, result lines) show only
// their first 5 lines with a "… +N lines" toggle instead of the full body at
// once; an exec tool, Read, Grep and Glob never reach here
// (`renderExecOutput`), and every other tool keeps the plain scrolling `pre`. an
// object-shaped result (spawn_agent's own shape, or anything else a bespoke
// tool sends back) never falls through to `JSON.stringify`: a
// readable link for spawn_agent, a labelled key-value list for any other
// object, `transcript` only needed for the former's session-select link.
function renderResultBody(content, toolName, transcript = null) {
  const wrap = document.createElement("div");
  wrap.className = "tool-result-body";
  if (content != null && typeof content === "object" && !Array.isArray(content)) {
    if (toolName === "spawn_agent" && transcript) {
      wrap.appendChild(renderSpawnAgentResult(content, transcript));
    } else {
      wrap.appendChild(fieldList(genericFields(content)));
    }
    return wrap;
  }
  const text = typeof content === "string" ? content : String(content ?? "");
  const pre = document.createElement("pre");
  pre.textContent = text;
  wrap.appendChild(pre);
  // Pinned to tail: a long, already-complete result opens showing its end,
  // the same convention the command output pane uses for a call still
  // running; needs the frame to lay the (now visible) node out
  // before scrollHeight is meaningful.
  requestAnimationFrame(() => {
    wrap.scrollTop = wrap.scrollHeight;
  });
  return wrap;
}

// A failed card's red header word before the duration: "Failed (exit N)"
// for a command with a code (Codex's compact exec cell, `compact.rs:94`),
// "Failed" for any other tool; a denied call reads a muted "Denied" instead.
function markToolCardFailed(state, code) {
  const failed = document.createElement("span");
  failed.className = "tool-card-failed";
  failed.textContent = code ? `Failed (${code})` : "Failed";
  state.statusEl.before(failed);
}

// The muted `Interrupted` header word, for a call a turn's end or a close
// cut off (`settlePendingCalls`, `fillToolCardResult`).
function markToolCardInterrupted(state) {
  const word = document.createElement("span");
  word.className = "tool-card-exit";
  word.textContent = "Interrupted";
  state.statusEl.before(word);
}

// How much an exploration result holds, `{count, noun}`: a text result (a
// Claude Code or Codex reader, text blocks included) counts its lines;
// Omnix's own readers count `content`'s lines, `entries` as paths and
// `matches` as lines. Claude Code's Glob lists files, and its Grep does
// too outside `content` mode, under a `Found N files` header; either says
// `No files found` or `No matches found` when nothing matched. `null` when
// the shape names nothing countable.
function explorationCount(name, content, input = null) {
  const lines = (text) => {
    const trimmed = text.replace(/\r?\n$/, "");
    return trimmed === "" ? 0 : trimmed.split(/\r?\n/).length;
  };
  if (content == null || typeof content !== "object" || Array.isArray(content)) {
    const text = execOutcome(name, content, null, false).text;
    const fileList = name === "Glob" || (name === "Grep" && input?.output_mode !== "content");
    if (name === "Grep" || name === "Glob") {
      if (/^No (files|matches) found/.test(text.trim())) return { count: 0, noun: fileList ? "file" : "line" };
      const header = /^Found (\d+) files?\b/.exec(text.trim());
      if (header && fileList) return { count: Number(header[1]), noun: "file" };
    }
    return { count: lines(text), noun: fileList ? "file" : null };
  }
  // A capped read counts the file lines it covered, from `total_lines`;
  // a capped listing or search lost items nobody counted, so it claims none.
  if (content.capped) {
    if (typeof content.content !== "string" || !Number.isFinite(content.total_lines)) return null;
    return { count: readCovered(content, input), noun: "line" };
  }
  if (typeof content.content === "string") return { count: lines(content.content), noun: "line" };
  if (Array.isArray(content.entries)) return { count: content.entries.length, noun: "path" };
  // `grep_files` returns `path:line:text` lines, a content-mode Grep's
  // shape, so it is counted in the same word.
  if (Array.isArray(content.matches)) return { count: content.matches.length, noun: "line" };
  return null;
}

// The text one of Omnix's own readers' results holds: `read_file`'s
// `content`, `list_dir`'s `entries` one per line, `grep_files`'s `matches`
// one per line (`path:line:text`, or a detailed match's fields in that
// order). `null` for any other object.
function ownReaderText(content) {
  if (typeof content.content === "string") return content.content;
  if (Array.isArray(content.entries)) return content.entries.join("\n");
  if (Array.isArray(content.matches)) {
    return content.matches
      .map((m) => (typeof m === "string" ? m : [m.file ?? m.path, m.line, m.text].filter((v) => v != null).join(":")))
      .join("\n");
  }
  return null;
}

// Whether a successful write created its file or changed one, as Codex's
// verbs need it: `apply_patch` names it per section already, and Claude
// Code's Write says `File created successfully` for a new file. `null`
// when the result does not say.
function writeKind(name, content) {
  if (name !== "Write" && name !== "Edit") return null;
  const text = typeof content === "string" ? content : contentPreviewText(content);
  if (name === "Write" && /File created successfully/i.test(text ?? "")) return "add";
  return "update";
}

// Inside a streak's body, a run of two or more consecutive reads
// that did not fail folds into one "Read N files" row (Codex's
// `exec_cell/render.rs` merges only pure reads); a search, a listing, a
// command, a failed read and a lone read keep their own row. A new read only
// ever lands at the tail, so it joins the run before it, or pairs with the
// plain read card before it; nothing else in the body moves, so an opened
// output keeps its scroll and a focused toggle its focus.
function joinReadRun(card, cwd) {
  const prev = card.previousElementSibling;
  if (prev?.classList.contains("read-run")) {
    prev.querySelector(".read-run-body").append(card);
    updateReadRunLine(prev, cwd);
    return;
  }
  if (isMergeableRead(prev)) {
    const run = readRun(false);
    prev.before(run);
    run.querySelector(".read-run-body").append(prev, card);
    updateReadRunLine(run, cwd);
  }
}

function isMergeableRead(el) {
  return el?.dataset?.read != null && el.dataset.alone == null;
}

// A failed read leaves the run it sat in: only that run's cards are
// regrouped, around the failure, and a part the reader opened stays open.
function splitReadRun(card, cwd) {
  const run = card.closest(".read-run");
  if (!run) return;
  const open = run.dataset.userOpen === "true";
  const cards = Array.from(run.querySelector(".read-run-body").children);
  const nodes = [];
  let part = [];
  const flush = () => {
    if (part.length > 1) {
      const next = readRun(open);
      if (open) next.dataset.userOpen = "true";
      next.querySelector(".read-run-body").append(...part);
      updateReadRunLine(next, cwd);
      nodes.push(next);
    } else nodes.push(...part);
    part = [];
  };
  for (const el of cards) {
    if (isMergeableRead(el)) part.push(el);
    else {
      flush();
      nodes.push(el);
    }
  }
  flush();
  run.replaceWith(...nodes);
}

// A run that is its streak's only row needs no header of its own: the
// streak's summary already reads "Read 3 files", so its cards show
// straight under it, as Claude desktop's summary opens onto its rows. Once
// a later row makes it one row among several it folds back to its one
// "Read N files" line, as Codex's exploring cell and Claude desktop's
// opened summary show it, unless the reader opened it (`userOpen`).
function markSoleRuns(body) {
  if (!body) return;
  for (const run of body.querySelectorAll(":scope > .read-run")) {
    const sole = body.children.length === 1;
    setRunOpen(run, sole || run.dataset.userOpen === "true");
    run.classList.toggle("is-sole", sole);
  }
}

function setRunOpen(run, open) {
  run.querySelector(".read-run-body").hidden = !open;
  run.querySelector(".read-run-line").setAttribute("aria-expanded", String(open));
  run.classList.toggle("is-open", open);
}

// One merged run: its header line, and its cards folded under it; a click
// on the line is the reader's own choice, kept across later rows.
function readRun(open) {
  const el = document.createElement("div");
  el.className = "line read-run";
  el.classList.toggle("is-open", open);
  const line = document.createElement("button");
  line.type = "button";
  line.className = "read-run-line";
  line.setAttribute("aria-expanded", String(open));
  const title = document.createElement("span");
  title.className = "read-run-title";
  const list = document.createElement("span");
  list.className = "read-run-names";
  line.append(toolKindGlyph("Read"), title, list, chevronGlyph());
  const body = document.createElement("div");
  body.className = "read-run-body";
  body.hidden = !open;
  line.addEventListener("click", () => {
    el.dataset.userOpen = String(body.hidden);
    setRunOpen(el, body.hidden);
  });
  el.append(line, body);
  return el;
}

// "Read 3 files" (or "Read src/a.rs" when every call read the same file,
// named from the session folder as the streak's summary names it), the
// files' names muted after it.
function updateReadRunLine(run, cwd) {
  const cards = Array.from(run.querySelector(".read-run-body").children);
  const paths = Array.from(new Set(cards.map((card) => card.dataset.read)));
  const names = paths.map((path) => (path.startsWith("call:") ? null : baseName(path))).filter(Boolean);
  run.querySelector(".read-run-title").textContent =
    paths.length === 1 && names.length === 1 ? `Read ${relativePath(cwd, paths[0])}` : `Read ${paths.length} files`;
  run.querySelector(".read-run-names").textContent = paths.length > 1 ? Array.from(new Set(names)).join(", ") : "";
}

// An exploration call's result as one muted count, Claude Code's
// own words ("Read 42 lines", "Found 3 lines", "Listed 5 paths"), opening
// onto the output `build` renders the first time it is asked for. A result
// with nothing to count shows its output at once, as there is no count to
// fold it behind; an empty one is plain text.
function foldedOutput(category, measured, build) {
  const count = measured?.count ?? null;
  if (count == null) return build();
  const wrap = document.createElement("div");
  wrap.className = "tool-output-fold";
  const noun = measured?.noun ?? (category === "list" ? "path" : "line");
  const plural = `${noun}s`;
  const verb = { read: "Read", search: "Found", list: "Listed" }[category];
  const label = `${verb} ${count} ${count === 1 ? noun : plural}`;
  if (count === 0) {
    const empty = document.createElement("span");
    empty.className = "tool-output-count";
    empty.textContent = label;
    wrap.appendChild(empty);
    return wrap;
  }
  const button = document.createElement("button");
  button.type = "button";
  button.className = "tool-output-count";
  button.setAttribute("aria-expanded", "false");
  // The flex gap spaces the chevron, so the label carries no trailing space.
  button.append(document.createTextNode(label), chevronGlyph());
  let body = null;
  button.addEventListener("click", () => {
    if (!body) {
      body = build();
      wrap.appendChild(body);
    } else {
      body.hidden = !body.hidden;
    }
    button.setAttribute("aria-expanded", String(!body.hidden));
  });
  wrap.appendChild(button);
  return wrap;
}

// A rotating chevron (a file row, a read run, a streak), CSS rotates it via
// the parent's open class or `aria-expanded` rather than swapping glyphs.
// Drawn, not the `›` character: a font sets that glyph small and near the
// baseline, where the Claude desktop app's `>` is full size and centred on the x-height.
function chevronGlyph() {
  const span = document.createElement("span");
  span.className = "chevron";
  span.setAttribute("aria-hidden", "true");
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("width", "14");
  svg.setAttribute("height", "14");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.5");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.innerHTML = '<path d="M6 3 11 8 6 13"/>';
  span.appendChild(svg);
  return span;
}

// A short text summary for the two channels that only ever
// carried a string (an `agent_done` pair's own summary, an Agent group's
// closing line), never `JSON.stringify` for an object-shaped result. A
// `{text: "..."}` shape reads its own text; a spawn-style `{child_id, ...}`
// shape reads "Started agent <id>"; anything else falls back to the same
// labelled `key: value` join `genericFields`'s rows use, joined with commas
// since this is one plain text line, not a `<dl>`.
function contentPreviewText(content) {
  if (typeof content === "string") return content;
  if (content == null) return "";
  if (typeof content === "object" && !Array.isArray(content)) {
    if (typeof content.text === "string" && content.text) return content.text;
    const childId = content.child_id ?? content.child ?? null;
    if (childId) return `Started agent ${childId}`;
    return Object.entries(content)
      .filter(([, value]) => value != null)
      .map(([key, value]) => `${key}: ${fieldValueText(value)}`)
      .join(", ");
  }
  return String(content);
}

// A tool row's own elapsed time: under a second in whole
// milliseconds (Codex's `format_duration`), under 10s to one decimal, above
// it to the nearest second, over a minute as "Xm Ys", the seconds rounded
// before the split so 119.6s reads "2m 0s", never "1m 60s".
// A call's own running time until `ts` (the item that closed it, or now
// when it carries none), less any span it spent parked on an approval.
export function callElapsed(state, ts) {
  const now = typeof ts === "number" ? ts : Date.now();
  const stillParked = state.parkedAt != null ? now - state.parkedAt : 0;
  return now - state.startedAt - state.parkedMs - stillParked;
}

function formatElapsed(ms) {
  const whole = Math.max(0, Math.round(ms));
  if (whole < 1000) return `${whole}ms`;
  const tenths = Math.round(whole / 100);
  if (tenths < 100) return `${(tenths / 10).toFixed(1)}s`;
  const seconds = Math.round(whole / 1000);
  if (seconds < 60) return `${seconds}s`;
  return `${Math.floor(seconds / 60)}m ${seconds % 60}s`;
}

// The end of turn divider's own line, "Xm Ys" from a minute up (as in
// "Worked for 6m 40s" or "2m 14s, 18.6k tokens") and "Ns" under it. A trailing
// ", <n>k cached" clause when the usage item carried a `cache_read` count,
// e.g. "Worked for 22s, 12.4k tokens, 231k cached".
function formatWorkedFor(ms, tokens, cached = null) {
  const totalSeconds = Math.round(ms / 1000);
  const m = Math.floor(totalSeconds / 60);
  const s = totalSeconds % 60;
  let text = m > 0 ? `Worked for ${m}m ${s}s` : `Worked for ${s}s`;
  if (tokens != null) text += `, ${formatTokens(tokens)} tokens`;
  if (cached != null) text += `, ${formatTokens(cached)} cached`;
  return text;
}

function formatTokens(n) {
  if (n >= 1000) return `${(n / 1000).toFixed(1)}k`;
  return String(n);
}

// The folded tool-call chip, in the CLI's own
// precedence: `path`, `file_path` and `notebook_path` are the exact keys
// Read/Edit/Write/Grep/Glob and the notebook tool carry (`isPath: true`, so
// the caller relativises it against the session's cwd); a `Bash` call has none
// of those, so its chip is the command itself, up to 48 characters ("python -m
// pytest -q", not just its first word). `null` when the input carries none of these, so the
// folded line falls back to the verb alone rather than a made up chip.
function toolChip(input) {
  if (!input || typeof input !== "object") return null;
  if (typeof input.path === "string") return { text: input.path, isPath: true };
  if (typeof input.file_path === "string") return { text: input.file_path, isPath: true };
  if (typeof input.notebook_path === "string") return { text: input.notebook_path, isPath: true };
  if (typeof input.command === "string" || Array.isArray(input.command)) {
    const command = commandText(input).trim();
    if (!command) return null;
    const text = command.length > 48 ? `${command.slice(0, 48)}…` : command;
    return { text, isPath: false };
  }
  return null;
}

// The short label of a result a fork wrote to close a call,
// read off its `forked` field (docs/omnix.md 4.10, `POST /sessions/{id}/fork`),
// never its words, or of a call a Stop cut off: the server's own error
// result marked `closed: "aborted"` (docs/omnix.md 4.10); null for any
// other result.
function forkClosing(data) {
  if (data.closed === "aborted") return "Interrupted";
  if (data.forked === "not_run") return "Not run";
  if (data.forked === "unknown") return "Outcome unknown";
  return null;
}

// The count buckets, one tool name to one category. Grep/Glob split out of
// "read" into their own "search" bucket ("Read 3 files, searched code", a
// search never carries a count of its own) rather than being folded into the
// file-read count. Edit/Write/apply_patch is an edit, Bash/run_command a command, anything
// else (a bespoke tool, an MCP tool) "other" rather than being dropped.
function toolCategory(rawName) {
  const name = normalizeToolName(rawName);
  if (["Read", "read_file"].includes(name)) return "read";
  if (["Glob", "Grep", "grep_files"].includes(name)) return "search";
  if (["LS", "list_dir"].includes(name)) return "list";
  if (["Edit", "Write", "apply_patch", "file_change"].includes(name)) return "write";
  if (isExecTool(name)) return "run";
  return "other";
}

// Appends `text` to `el` with the command a run call names set as inline
// code, as the decision line sets it, so a command reads one way on every
// flow line; any other text stays plain. Every line names the command last,
// so the last match is it, never a word before it that holds the same text.
function withCommand(el, text, call) {
  const command = call?.category === "run" ? call.chip : null;
  const at = command ? text.lastIndexOf(command) : -1;
  if (at < 0) {
    el.append(text);
    return;
  }
  const code = document.createElement("code");
  code.textContent = command;
  el.append(text.slice(0, at), code, text.slice(at + command.length));
}

// What a call its decision line already denied or cancelled asked for,
// worded so it never reads as done: "asked to read .env" beside "Read
// src/big.rs", whose imperative and past tense are one word. A write
// takes its card header's verb, "write" for a Write or an add-only
// patch, else "edit".
function askedPhrase(call, cwd) {
  const rows = call.rows ?? [];
  const target = call.chip ? ` ${call.chip}` : "";
  switch (call.category) {
    case "write": {
      const adds = rows.length > 0 && rows.every((row) => row.kind === "add");
      const verb = call.tool === "Write" || (call.tool === "apply_patch" && adds) ? "write" : "edit";
      const files =
        rows.length === 1
          ? (rows[0].relPath ?? relativePath(cwd, rows[0].path))
          : rows.length > 1
            ? countPhrase(rows.length, "file")
            : "files";
      return `asked to ${verb} ${files}`;
    }
    case "read":
      return `asked to read${target || " a file"}`;
    case "search":
      return `asked to search${call.chip ? ` for ${call.chip}` : " code"}`;
    case "list":
      return `asked to list${target || " a folder"}`;
    case "run":
      return `asked to run${target || " a command"}`;
    default:
      return `asked to use ${toolDisplayName(call.tool)}${target}`;
  }
}

// A failed, denied or interrupted call named verb first, for a streak
// holding nothing else: "Failed to apply patch", "Failed to add
// notes2.txt", "Denied the edit to draft.txt", "Denied reading .env",
// "Interrupted while running npm run lint". A call names the one file it
// touched, a patch of several the patch.
function unsettledPhrase(call, cwd) {
  const rows = call.rows ?? [];
  const file = rows.length === 1 ? (rows[0].relPath ?? relativePath(cwd, rows[0].path)) : null;
  if (call.outcome === "interrupted") {
    // The denial's shape with the cut named instead: "Interrupted while
    // running npm run lint", "Interrupted while reading .env",
    // "Interrupted the edit to draft.txt".
    const target = call.category === "write" ? file : call.chip;
    const rest = deniedPhrase(call.category, target ?? null, call.tool).replace(/^Denied /, "");
    return `Interrupted ${/^\w+ing\b/.test(rest) ? "while " : ""}${rest}`;
  }
  if (call.outcome !== "failed") {
    const target = call.category === "write" ? (file ?? (rows.length > 1 ? countPhrase(rows.length, "file") : null)) : call.chip;
    return deniedPhrase(call.category, target ?? null, call.tool);
  }
  const chip = call.category === "run" ? null : call.chip;
  switch (call.category) {
    case "write":
      if (file) return `Failed to ${failedVerb(rows[0], call.tool)} ${file}`;
      if (call.tool === "apply_patch") return "Failed to apply patch";
      return `Failed to edit ${countPhrase(rows.length, "file")}`;
    case "read":
      return `Failed to read ${chip ?? "a file"}`;
    case "search":
      return "Failed to search code";
    case "list":
      return `Failed to list ${chip ?? "a folder"}`;
    case "run":
      return "Failed to run a command";
    default:
      return `Failed to use ${toolDisplayName(call.tool)}`;
  }
}

// The verb a failed one-file write takes, in the words the rest of the
// card uses: a patch's Add File section "add", its Delete File "delete", a
// Write "write", anything else "edit".
function failedVerb(row, tool) {
  if (row.kind === "add") return "add";
  if (row.kind === "delete") return "delete";
  return tool === "Write" ? "write" : "edit";
}

// A denial in one wording, whether it lands on a streak's line (a hook's
// or codex's own denial, which leaves no decision item) or a decision
// line: "Denied the edit to draft.txt", "Denied reading .env", "Denied
// running cargo test". `target` is the file, folder, pattern or command,
// when known.
function deniedPhrase(category, target, tool) {
  return decisionPhrase("Denied", category, target, tool).join("");
}

// A decision's sentence as `[lead, target]`, verb first as Codex's lines
// read, so the decision line can set its command target in mono and the
// rest in sans: "Allowed running " and "cargo test". `target` is "" when
// the sentence names none.
function decisionPhrase(verb, category, target, tool) {
  switch (category) {
    case "write":
      if (target) return [`${verb} the edit to `, target];
      return [tool === "apply_patch" ? `${verb} the patch` : `${verb} the edit`, ""];
    case "read":
      return [`${verb} reading `, target ?? "a file"];
    case "search":
      return target ? [`${verb} searching for `, target] : [`${verb} the search`, ""];
    case "list":
      return [`${verb} listing `, target ?? "a folder"];
    case "run":
      return target ? [`${verb} running `, target] : [`${verb} a command`, ""];
    default:
      return [`${verb} ${toolDisplayName(tool ?? "the call")}${target ? " " : ""}`, target ?? ""];
  }
}

// "a command" for one, "3 commands" for more ("Ran a command"
// wording, never "Ran 1 command").
function countPhrase(n, singular) {
  return n === 1 ? `a ${singular}` : `${n} ${singular}s`;
}

function baseName(path) {
  return String(path).split(/[\\/]/).pop();
}

function capitalize(text) {
  return text.length ? text[0].toUpperCase() + text.slice(1) : text;
}

// A `compaction` item's own two shapes (docs/omnix.md 4.10): the provider's own
// compaction names no model at all, so the notice falls back to "the
// assistant" rather than guessing one; the loop's own cheap summarizer
// branch always carries `model`.
function compactionNoticeText(data) {
  const model = data?.model || "the assistant";
  return `Context summarised by ${model}, earlier turns are no longer sent.`;
}

function contextNoticeText(data) {
  const n = Array.isArray(data?.applied_edits) ? data.applied_edits.length : 0;
  return n === 1 ? "Context edited: 1 edit applied." : `Context edited: ${n} edits applied.`;
}

function sizeText(bytes) {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function fileGlyph() {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("width", "14");
  svg.setAttribute("height", "14");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.5");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  svg.innerHTML = '<path d="M9 1.5H4.5a1 1 0 0 0-1 1v11a1 1 0 0 0 1 1h7a1 1 0 0 0 1-1V5L9 1.5z"/><path d="M9 1.5V5h3.5"/>';
  return svg;
}

// Icon consistency: a shared small inline-SVG builder, hand
// written per glyph (no icon font, no library), the same stroke weight and
// size `fileGlyph` above already uses, so every tool card header carries one
// consistent monochrome mark for its own kind rather than a sparkle on some
// and nothing on others.
function svgGlyph(inner) {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("width", "14");
  svg.setAttribute("height", "14");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.5");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  svg.innerHTML = inner;
  return svg;
}

function terminalGlyph() {
  return svgGlyph(
    '<rect x="1.5" y="2.5" width="13" height="11" rx="1.5"/><path d="M4 6.2 6.8 8 4 9.8"/><path d="M8.3 10.5h3.2"/>',
  );
}

function folderGlyph() {
  return svgGlyph('<path d="M1.5 4a1 1 0 0 1 1-1h3.6l1.5 1.8h5.9a1 1 0 0 1 1 1V12.5a1 1 0 0 1-1 1h-11a1 1 0 0 1-1-1Z"/>');
}

function searchGlyph() {
  return svgGlyph('<circle cx="6.8" cy="6.8" r="4.3"/><path d="M10 10 13.8 13.8"/>');
}

function pencilGlyph() {
  return svgGlyph('<path d="M10.6 2.4 13.6 5.4 4.9 14.1 1.6 14.4 1.9 11.1Z"/><path d="M9.2 3.8 12.2 6.8"/>');
}

function plusGlyph() {
  return svgGlyph('<path d="M8 2.5v11"/><path d="M2.5 8h11"/>');
}

function agentGlyph() {
  return svgGlyph('<circle cx="8" cy="5.2" r="2.4"/><path d="M2.7 13.8c0-2.9 2.4-5 5.3-5s5.3 2.1 5.3 5"/>');
}

function genericToolGlyph() {
  return svgGlyph('<circle cx="8" cy="8" r="6"/><path d="M8 5.2v3l2 1.4"/>');
}

// One glyph per tool kind (terminal, file, search, pencil, plus,
// agent, generic fallback), decided by name alone, never mixed with a
// delegated-or-not check, which the "via <Provider>" label appended next
// to the name carries (`delegatedLabel`).
function toolKindGlyph(name) {
  if (isExecTool(name)) return terminalGlyph();
  if (["Read", "Write", "read_file"].includes(name)) return fileGlyph();
  if (["LS", "list_dir"].includes(name)) return folderGlyph();
  if (["Grep", "Glob", "grep_files"].includes(name)) return searchGlyph();
  if (["Edit", "apply_patch", "file_change"].includes(name)) return pencilGlyph();
  if (name === "spawn_agent" || name === "Agent" || name === "Task") return agentGlyph();
  if (/create|add/i.test(name)) return plusGlyph();
  return genericToolGlyph();
}

// A write card's header stat, the sum over its files; hidden when a file's
// count is unknown (`countsKnown`), rather than claiming a `+0 -0`.
function totalStatChip(rows, className = "tool-card-header-stat") {
  const chip = diffStatChip(
    rows.reduce((n, r) => n + r.added, 0),
    rows.reduce((n, r) => n + r.removed, 0),
    className,
  );
  chip.hidden = rows.length === 0 || !rows.every(countsKnown);
  return chip;
}

// The files changed card's title glyph: a document with a plus and a
// minus, as the Claude desktop app draws its diff mark.
function diffGlyph() {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("width", "16");
  svg.setAttribute("height", "16");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.3");
  svg.setAttribute("aria-hidden", "true");
  svg.classList.add("files-changed-glyph");
  for (const d of ["M4 1.5h5.5L12.5 4.5V14.5H4Z", "M8.25 5.5v4M6.25 7.5h4", "M6.25 12h4"]) {
    const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
    path.setAttribute("d", d);
    svg.appendChild(path);
  }
  return svg;
}

// An attached image at full size over the whole window: Escape, the close
// control or a click on the backdrop closes it and gives focus back to the
// thumbnail that opened it.
function openImageOverlay(url, name) {
  const opener = document.activeElement;
  const overlay = document.createElement("div");
  overlay.className = "image-overlay";
  overlay.setAttribute("role", "dialog");
  overlay.setAttribute("aria-modal", "true");
  overlay.setAttribute("aria-label", name);
  const img = document.createElement("img");
  img.src = url;
  img.alt = name;
  const close = document.createElement("button");
  close.type = "button";
  close.className = "image-overlay-close";
  close.setAttribute("aria-label", "Close");
  close.textContent = "×";
  overlay.append(img, close);
  function shut() {
    document.removeEventListener("keydown", onKey, true);
    overlay.remove();
    opener?.focus?.();
  }
  function onKey(e) {
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      shut();
    }
  }
  overlay.addEventListener("click", (e) => {
    if (e.target !== img) shut();
  });
  document.addEventListener("keydown", onKey, true);
  document.body.appendChild(overlay);
  close.focus();
}

// An `auto.decision` item's line in the contract's
// words, `Auto: allowed`, `Auto: asked` or `Auto: denied`, then
// ` (<model>)` when a model was asked and `: <reason>`; `error` for a deny.
export function autoDecisionText(data) {
  const verb = { allow: "allowed", ask: "asked", deny: "denied" }[data?.verdict] ?? String(data?.verdict ?? "");
  let text = `Auto: ${verb}`;
  if (data?.model) text += ` (${data.model})`;
  if (data?.reason) text += `: ${data.reason}`;
  return { text, error: data?.verdict === "deny" };
}

// `{server, tool}` for an MCP server's tool,
// `mcp__<server>__<tool>`, never Omnix's own bridge (`mcp__omnix__`, read
// as its bare twin); null for anything else, a non-string included.
export function mcpToolParts(name) {
  if (typeof name !== "string" || !name.startsWith("mcp__") || name.startsWith("mcp__omnix__")) return null;
  const rest = name.slice(5);
  const at = rest.indexOf("__");
  if (at <= 0 || at + 2 >= rest.length) return null;
  return { server: rest.slice(0, at), tool: rest.slice(at + 2) };
}

// The approval card for one parked `approval.needed` event: allow, deny, or
// allow for the rest of this session (`remember: true`), each a `decide`
// call over the contract.
//
// The card does not dump `data.input` as JSON in a `<pre>` that scrolls
// sideways; Codex shows an inline diff for a patch and a single command line for
// a shell call, and so does this card. `apply_patch`'s input carries `{path, diff}` (the same shape
// transcript.js's `patchRow` already reads off a real `tool.call`/
// `tool.result` pair); `run_command`'s carries `{command: [...]}` (the tool
// spec in `crates/omnix/src/tools/mod.rs`). Every other tool keeps the JSON,
// pretty printed and wrapped instead of scrolled.
//
// A delegated `Edit` or `Write` would fall
// into that last "every other tool" branch, dumping `old_string`/
// `new_string`/`content` as escaped JSON, so `Edit` and `Write` build the
// same client side diff `transcript.js`'s own delegated rows use
// (`diff.js`'s `unifiedDiff`), and `Bash` (the CLI's own shell tool name,
// as opposed to Omnix's `run_command`) reads as the same mono command line.

import { decide } from "./api.js";
import { delegatedEditRow, diffBody, fileTitle, patchFileRows, relativePath, renderInlineDiff } from "./diff.js";
import { commandText, highlightShellLine, isExecTool } from "./exec.js";
import { spawnAgentFields, spawnHeading, fieldList } from "./transcript.js";
import { trustHookRows } from "./items.js";

// The numbered option list (Codex's overlay keys and wording plus Claude
// Code's own note field). Each option's key (y/a/n), and the
// exact sentence a reader sees, both on the option row and (glyph-prefixed)
// on the decision line `transcript.js`'s `pushDecisionLine` writes once this
// settles.
const OPTIONS = [
  { key: "y", label: "1. Yes (y)" },
  { key: "a", label: "2. Yes, for this session (a)" },
  { key: "n", label: "3. No, and tell the model what to do instead (n)" },
];

// The line an escalation's card reads under its title, the
// mode the one call asks for and the model's justification; null for any
// other call.
export function escalationLine(name, input) {
  if (!["run_command", "apply_patch"].includes(name) || !input || typeof input !== "object") return null;
  if (typeof input.sandbox !== "string") return null;
  const why = typeof input.justification === "string" ? input.justification.trim() : "";
  return `Outside the sandbox, under ${input.sandbox}${why ? `: ${why}` : ""}`;
}

// An option's words, its key hint (` (y)`) in a span of its own, which the
// phone layout hides: a phone has no key to press.
function setOption(button, label) {
  const m = / (\([a-z]\))$/.exec(label);
  button.textContent = m ? label.slice(0, m.index) : label;
  if (m) {
    const key = document.createElement("span");
    key.className = "option-key";
    key.textContent = ` ${m[1]}`;
    button.appendChild(key);
  }
}

export class ApprovalCard {
  constructor(el) {
    this.el = el;
    this.bodyEl = el.querySelector(".body");
    this.current = null;
    this.noteOpen = false;
    this.allowBtn = el.querySelector(".allow");
    this.allowSessionBtn = el.querySelector(".allow-session");
    this.denyBtn = el.querySelector(".deny");
    // Item: a numbered option list, Codex's wording, rather than the three
    // bare "Allow"/"Allow for session"/"Deny" labels this card shipped
    // with; the buttons themselves are index.html's own (owned by the
    // shell), only their text and behaviour change here.
    setOption(this.allowBtn, OPTIONS[0].label);
    setOption(this.allowSessionBtn, OPTIONS[1].label);
    setOption(this.denyBtn, OPTIONS[2].label);
    this.optionEls = [this.allowBtn, this.allowSessionBtn, this.denyBtn];
    // The selected row keeps its pointer while the card waits, dimmed once
    // focus leaves the card (a click on the transcript), so the person
    // still sees which option Enter would pick on the way back.
    for (const option of this.optionEls) {
      option.addEventListener("focus", () => {
        for (const other of this.optionEls) other.classList.toggle("is-selected", other === option);
      });
    }
    this.allowBtn.addEventListener("click", () => this.answer(true, false));
    this.allowSessionBtn.addEventListener("click", () => this.answer(true, true));
    this.denyBtn.addEventListener("click", () => (this.current?.noNote ? this.answer(false, false) : this.openDenyNote()));
    // The note field and footer hint are built once, appended after the
    // existing button row (index.html owns that row's own markup; these are
    // new siblings this module adds itself, not an edit to that file).
    this.noteWrap = document.createElement("div");
    this.noteWrap.className = "approval-note-wrap";
    this.noteWrap.hidden = true;
    this.noteInput = document.createElement("textarea");
    this.noteInput.className = "approval-note";
    this.noteInput.placeholder = "Tell the model what to do instead";
    this.noteSend = document.createElement("button");
    this.noteSend.type = "button";
    this.noteSend.className = "approval-note-send";
    this.noteSend.textContent = "Send";
    this.noteSend.addEventListener("click", () => this.confirmDeny());
    this.noteInput.addEventListener("keydown", (e) => {
      if (e.key === "Enter" && !e.shiftKey) {
        e.preventDefault();
        this.confirmDeny();
      } else if (e.key === "Escape" || e.key === "Tab") {
        e.preventDefault();
        this.closeDenyNote();
      }
    });
    this.noteWrap.append(this.noteInput, this.noteSend);
    (this.denyBtn.parentElement ?? this.el).appendChild(this.noteWrap);
    // The footer names the two keys a reader cannot see on a
    // row; y, a and n sit at each row's end already.
    this.hint = document.createElement("div");
    this.hint.className = "approval-hint";
    const key = (text) => Object.assign(document.createElement("b"), { textContent: text });
    this.hint.append(key("Enter"), " to confirm, ", key("Esc"), " to deny");
    this.el.appendChild(this.hint);

    this.onKeydown = (e) => this.handleKeydown(e);
    document.addEventListener("keydown", this.onKeydown);
  }

  // y/a/n answer at once; arrows move a roving focus ring
  // across the three options; Enter chooses whichever is focused; Tab on
  // the deny row opens its note; Escape denies with no note. Never while
  // the person types elsewhere (the composer stays live beside the card)
  // or holds a modifier, and Escape only from inside the card, since a
  // menu or dialog elsewhere closes on it.
  handleKeydown(e) {
    if (!this.current || this.el.hidden) return;
    if (this.noteOpen) return; // the note's own textarea owns Enter/Escape while open
    if (e.ctrlKey || e.metaKey || e.altKey || e.defaultPrevented) return;
    if (e.target?.closest?.("input, textarea, select, [contenteditable='true']")) return;
    const key = e.key.toLowerCase();
    if (key === "y") {
      e.preventDefault();
      this.answer(true, false);
    } else if (key === "a") {
      e.preventDefault();
      // A trust proposal has no "for this session": trust is per hash; an
      // escalation's approval is never remembered.
      if (!this.current.trust && !this.current.escalation) this.answer(true, true);
    } else if (key === "n" && this.current.noNote) {
      e.preventDefault();
      this.answer(false, false);
    } else if (key === "n" || (e.key === "Tab" && !e.shiftKey && document.activeElement === this.denyBtn)) {
      e.preventDefault();
      this.openDenyNote();
    } else if (e.key === "Escape" && this.el.contains(document.activeElement)) {
      e.preventDefault();
      this.answer(false, false);
    } else if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      this.moveFocus(e.key === "ArrowDown" ? 1 : -1);
    } else if (e.key === "Enter") {
      const idx = this.optionEls.indexOf(document.activeElement);
      if (idx !== -1) {
        e.preventDefault();
        this.optionEls[idx].click();
      }
    }
  }

  moveFocus(delta) {
    // From outside the card an arrow first goes back to the selected row.
    const focused = this.optionEls.indexOf(document.activeElement);
    const selected = this.optionEls.findIndex((el) => el.classList.contains("is-selected"));
    const idx = focused !== -1 ? focused + delta : Math.max(selected, 0);
    const next = (idx + this.optionEls.length) % this.optionEls.length;
    this.optionEls[next].focus();
  }

  // The deny path's own note field (Claude Code's note-on-answer, spec
  // section 1): "n", Tab on option 3 or a click on it reveals it instead of
  // denying at once, so a person can say what to do instead before the
  // decision is sent. The note rides the decision itself, so the
  // model reads it in the denied call's result and the decision line shows
  // it, live and on replay. Only a denial takes one: Codex's approve rows
  // take none, and a CLI permission answer has no field to carry it.
  openDenyNote() {
    this.noteOpen = true;
    this.noteWrap.hidden = false;
    this.noteInput.focus();
  }

  // Escape or Tab backs out of the note to the deny row, keeping the text
  // for the next time it opens on this card.
  closeDenyNote() {
    this.noteOpen = false;
    this.noteWrap.hidden = true;
    this.denyBtn.focus();
  }

  async confirmDeny() {
    const note = this.noteInput.value.trim();
    this.noteOpen = false;
    this.noteWrap.hidden = true;
    await this.answer(false, false, note || null);
  }

  // `cwd`, optional: the session's own cwd, so a diff's path title
  // reads relative with the absolute in its own `title` attribute instead of
  // a 90 character absolute filling the card.
  show(sessionId, turnId, data, cwd = null) {
    const trust = data.kind === "trust" || data.name === "trust";
    const escalation = trust ? null : escalationLine(data.name, data.input);
    // The usage guard's question is answered once, like an
    // escalation: the server never remembers a yes to it.
    const guard = data.kind === "guard" || data.name === "guard";
    const once = !!escalation || guard;
    // A trust or guard No ends the turn with no call to tell the model about,
    // so it takes no note.
    this.current = { sessionId, turnId, toolCallId: data.tool_call_id, trust, escalation: once, noNote: trust || guard };
    this.noteOpen = false;
    this.noteWrap.hidden = true;
    this.noteInput.value = "";
    // The hooks' trust proposal: the
    // project's hooks by event, matcher, command and hash, trusted or not
    // through the same decide route; no "for this session" and no note.
    setOption(this.allowBtn, trust ? "1. Trust these hooks (y)" : OPTIONS[0].label);
    // An escalation drops the session option, so its No is option 2.
    setOption(
      this.denyBtn,
      trust
        ? "2. Don't trust (n)"
        : guard
          ? "2. No (n)"
          : once
            ? "2. No, and tell the model what to do instead (n)"
            : OPTIONS[2].label,
    );
    this.allowSessionBtn.hidden = trust || once;
    this.optionEls = trust || once ? [this.allowBtn, this.denyBtn] : [this.allowBtn, this.allowSessionBtn, this.denyBtn];
    this.el.classList.toggle("is-trust", trust);
    if (trust) {
      this.renderEscalation(null);
      this.renderAuto(null);
      this.el.querySelector(".title").textContent = "Trust this project's hooks?";
      this.renderReason({
        reason: `${data.input?.root ?? "This project"} runs these hooks. None runs until you trust them, and a changed hook asks again.`,
      });
      this.renderTrustBody(data.input);
      this.el.hidden = false;
      this.el.setAttribute("role", "alertdialog");
      this.allowBtn.focus();
      return;
    }
    // Item: a per-kind question title, plus an optional "Reason" line when
    // the server gave one (`data.reason`: a guard's, a mod's ask) or the
    // tool call itself carried one (a permission tool's own `reason`
    // field), instead of one generic sentence for every kind.
    this.el.querySelector(".title").textContent = questionTitle(data.name, data.input);
    this.renderReason({ reason: approvalReason(data) });
    this.renderAuto(data.auto_reason);
    this.renderEscalation(escalation);
    this.renderBody(data.name, data.input, cwd);
    this.el.hidden = false;
    // The role only while shown: a hidden card that still
    // claims `alertdialog` is a second dialog to anything that looks for one.
    this.el.setAttribute("role", "alertdialog");
    this.allowBtn.focus();
  }

  // The escalation's mode and justification under the
  // title, after the call's own reason when it has one.
  renderEscalation(line) {
    const existing = this.el.querySelector(".approval-escalation");
    if (existing) existing.remove();
    if (!line) return;
    const el = document.createElement("div");
    el.className = "approval-escalation";
    el.textContent = line;
    (this.el.querySelector(".approval-reason") ?? this.el.querySelector(".title")).after(el);
  }

  // The reason auto mode's classifier asked instead of
  // deciding (`auto_reason`, set by `transcript.js` from the
  // `auto.decision` before this park), right above the buttons.
  renderAuto(reason) {
    this.el.querySelector(".approval-auto")?.remove();
    if (!reason) return;
    const el = document.createElement("div");
    el.className = "approval-auto";
    el.textContent = `Auto: ${reason}`;
    const actions = this.allowBtn.parentNode;
    if (actions?.parentNode === this.el) this.el.insertBefore(el, actions);
    else this.el.appendChild(el);
  }

  renderReason(input) {
    const existing = this.el.querySelector(".approval-reason");
    if (existing) existing.remove();
    const reason = input && typeof input === "object" ? input.reason : null;
    if (!reason) return;
    const el = document.createElement("div");
    el.className = "approval-reason";
    el.textContent = `Reason: ${reason}`;
    this.el.querySelector(".title").after(el);
  }

  renderTrustBody(input) {
    this.bodyEl.innerHTML = "";
    this.bodyEl.className = "body trust";
    const list = document.createElement("ul");
    list.className = "trust-hooks";
    for (const row of trustHookRows(input)) {
      const li = document.createElement("li");
      const event = document.createElement("span");
      event.className = "trust-event";
      event.textContent = row.matcher ? `${row.event} · ${row.matcher}` : row.event;
      const runs = document.createElement("code");
      runs.className = "trust-runs";
      runs.textContent = row.runs;
      const hash = document.createElement("span");
      hash.className = "trust-hash";
      hash.textContent = row.hash;
      hash.title = "The hook's sha256, first 12 characters";
      li.append(event, runs, hash);
      list.appendChild(li);
    }
    this.bodyEl.appendChild(list);
  }

  renderBody(name, input, cwd = null) {
    this.bodyEl.innerHTML = "";
    this.bodyEl.className = "body";
    const fields = approvalFields(name, input);
    if (name === "apply_patch" && typeof input?.patch === "string") {
      // The real tool's Codex patch, one titled diff per file in
      // Codex's verbs ("Added notes.txt", "Edited old.txt → new.txt",
      // "Deleted stale.txt"); a deleted file has no lines to show.
      this.bodyEl.classList.add("diff");
      for (const row of patchFileRows(input.patch, cwd)) {
        this.bodyEl.appendChild(fileTitle(row));
        if (row.kind !== "delete") this.bodyEl.appendChild(renderInlineDiff(row.diff));
      }
    } else if (name === "apply_patch") {
      // An old `{path, diff}` input: someone else's diff text, its headers
      // dropped (`diffBody`) so none reads as a removed line.
      this.bodyEl.classList.add("diff");
      const body = diffBody(input?.diff ?? "");
      const path = String(input?.path ?? "?");
      this.bodyEl.appendChild(
        fileTitle({
          path,
          relPath: relativePath(cwd, path),
          kind: "update",
          added: body.filter((l) => l.startsWith("+")).length,
          removed: body.filter((l) => l.startsWith("-")).length,
        }),
      );
      this.bodyEl.appendChild(renderInlineDiff(body.join("\n")));
    } else if (name === "Edit" || name === "Write") {
      // Titled as the tool card titles it, verb and counts. Whether a
      // Write creates its file is known only once it ran (its result says
      // so), so before that it reads "Edited".
      this.bodyEl.classList.add("diff");
      const row = delegatedEditRow(name, input ?? {});
      this.bodyEl.appendChild(fileTitle({ ...row, kind: "update", relPath: relativePath(cwd, row.path) }));
      this.bodyEl.appendChild(renderInlineDiff(row.diff));
    } else if (isExecTool(name)) {
      this.bodyEl.classList.add("command");
      // Item: the command body carries the same "$ " prefix the expanded
      // tool row's own command block uses, so a shell call reads as
      // one instead of a bare line of text, coloured by the same
      // highlighter, so one command never reads two ways on one screen.
      // On `--field`, dark then light: `--info` 7.41/5.39, `--ok`
      // 6.56/5.07, `--wait` 7.12/5.93.
      this.bodyEl.innerHTML = `$ ${highlightShellLine(commandText(input) ?? "")}`;
    } else if (fields) {
      // A spawn reads as its fields, the agent type first, as
      // its transcript card does, never as the raw input.
      this.bodyEl.classList.add("fields");
      this.bodyEl.appendChild(fieldList(fields));
    } else {
      this.bodyEl.classList.add("json");
      this.bodyEl.textContent = JSON.stringify(input, null, 2);
    }
  }

  // Focus the card held goes back to the composer, so the
  // next keystroke lands where the person types; focus elsewhere stays.
  hide() {
    const hadFocus = this.el.contains(document.activeElement);
    this.current = null;
    this.noteOpen = false;
    this.noteWrap.hidden = true;
    this.el.hidden = true;
    this.el.removeAttribute("role");
    this.renderAuto(null);
    if (hadFocus) document.querySelector("#composer textarea")?.focus();
  }

  // `note`, only ever set on the deny path (`confirmDeny`), travels on
  // the decision itself (`POST /sessions/{id}/decisions`' `note`).
  async answer(allow, remember, note = null) {
    if (!this.current) return;
    const { sessionId, turnId, toolCallId } = this.current;
    this.hide();
    try {
      await decide(sessionId, turnId, toolCallId, allow, remember, note);
    } catch (err) {
      console.error("decide failed", err);
    }
  }
}

// The labelled rows an approval card shows for a call that has its own
// field shape (a spawn, on the own loop or the MCP bridge), else null.
export function approvalFields(name, input) {
  if (isSpawn(name)) return spawnAgentFields(input);
  return null;
}

function isSpawn(name) {
  return name === "spawn_agent" || name === "mcp__omnix__spawn_agent";
}

// The reason a card gives: the server's own (`data.reason`, a guard's or a
// mod's ask), else the call's (`input.reason`).
export function approvalReason(data) {
  if (typeof data?.reason === "string" && data.reason) return data.reason;
  const input = data?.input;
  return input && typeof input === "object" && typeof input.reason === "string" ? input.reason : null;
}

// A per-kind question title, rather than one generic
// "<name> needs your decision" sentence for every tool. A spawn names its
// heading, `Allow reviewer(Review the diff)?`, as its transcript row does.
export function questionTitle(name, input) {
  if (name === "guard") return "Go on?";
  if (name === "apply_patch" || name === "Edit" || name === "Write") return "Make these edits?";
  if (isExecTool(name)) return "Run this command?";
  if (isSpawn(name)) return `Allow ${spawnHeading(input)}?`;
  return `Allow ${name}?`;
}

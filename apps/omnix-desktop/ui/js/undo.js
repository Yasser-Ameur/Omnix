// Undo and Redo on a turn's "Modified N files" card. A turn whose
// log holds a `checkpoint.files` item naming at least one file can be undone
// (`POST .../turns/{turn}/undo`, docs/omnix.md 4.10); Undo asks first in a dialog
// listing those files, the server's own list (a command's writes included),
// then the card reads "Undone" with Redo. The card's state is drawn from the
// log's `undo` and `redo` items alone, never from the post's answer, so a
// replay shows the same card. While a turn runs the server refuses both, so
// the buttons wait disabled.

import { undoTurn } from "./api.js";
import { reasonOf } from "./rename.js";

export class UndoCards {
  // `sessionId` reads the transcript's session at click time.
  constructor(sessionId) {
    this.sessionId = sessionId;
    // turn id -> {undone, files, cards: [{card, actions, error}]}; a turn a
    // steer chained draws one card per `turn.done`, all undone together.
    this.turns = new Map();
    this.busy = "";
  }

  // Adds the Undo control to `card`'s header row `top`; `files` are the
  // turn's files as its latest `checkpoint.files` item lists them.
  attach(turn, card, top, files) {
    let entry = this.turns.get(turn);
    if (!entry) {
      entry = { undone: false, files, cards: [] };
      this.turns.set(turn, entry);
    }
    entry.files = files;
    const actions = document.createElement("div");
    actions.className = "files-changed-actions";
    // Its own line under the header row, so a long reason never squeezes
    // the title and totals.
    const error = document.createElement("span");
    error.className = "files-changed-error";
    error.setAttribute("role", "status");
    top.append(actions, error);
    entry.cards.push({ card, actions, error });
    this.draw(turn);
  }

  // An `undo` (`undone` true) or `redo` item for `turn`: whether it changed
  // the turn's state, so its caller moves the running totals only once.
  set(turn, undone) {
    const entry = this.turns.get(turn);
    if (!entry || entry.undone === undone) return false;
    entry.undone = undone;
    this.draw(turn);
    return true;
  }

  // Why Undo and Redo wait, as the server's 409 words it: "a turn is
  // running", "a turn is waiting for approval", or "" when neither.
  setBusy(busy) {
    if (this.busy === busy) return;
    this.busy = busy;
    for (const turn of this.turns.keys()) this.draw(turn);
  }

  // `/undo` and `/redo` act on the newest
  // turn the cards' own buttons would: the newest not undone whose files
  // the server named (after the same dialog), or the newest undone. A
  // sentence for a flash when nothing applies or a turn holds them back,
  // else null.
  undoLatest(redo = false) {
    if (this.busy) return `/${redo ? "redo" : "undo"} is not available while ${this.busy}`;
    const turns = [...this.turns.entries()].reverse();
    const found = turns.find(([, e]) => (redo ? e.undone : !e.undone && e.files.length > 0));
    if (!found) return redo ? "Nothing to redo" : "Nothing to undo";
    const [turn, entry] = found;
    if (redo) {
      undoTurn(this.sessionId(), turn, true).catch((err) => {
        for (const { error } of entry.cards) error.textContent = `Could not redo: ${reasonOf(err)}`;
      });
    } else {
      confirmUndo(entry.files, () => undoTurn(this.sessionId(), turn, false));
    }
    return null;
  }

  // Drops every control drawn so far: a fork's copied turns cannot be
  // undone from the fork (their snapshot stays with the source).
  clear() {
    for (const entry of this.turns.values()) {
      for (const { card, actions, error } of entry.cards) {
        actions.remove();
        error.remove();
        card.classList.remove("is-undone");
      }
    }
    this.turns.clear();
  }

  draw(turn) {
    const entry = this.turns.get(turn);
    for (const { card, actions, error } of entry.cards) {
      card.classList.toggle("is-undone", entry.undone);
      // An undone row's diff is no longer in the files: it closes and
      // leaves the tab order (the CSS stops its clicks).
      // A one-file card's header opens its diff too; that diff follows the
      // header's row rather than the header itself.
      for (const row of card.querySelectorAll(".opens-diff")) {
        row.tabIndex = entry.undone ? -1 : 0;
        if (entry.undone && row.classList.contains("is-open")) {
          row.classList.remove("is-open");
          row.setAttribute("aria-expanded", "false");
          const top = row.parentElement?.classList.contains("files-changed-top") ? row.parentElement : row;
          if (top.nextElementSibling) top.nextElementSibling.hidden = true;
        }
      }
      actions.replaceChildren();
      error.textContent = "";
      const button = document.createElement("button");
      button.type = "button";
      button.className = "files-changed-undo";
      button.disabled = !!this.busy;
      if (this.busy) button.title = `Unavailable while ${this.busy}`;
      if (entry.undone) {
        const label = document.createElement("span");
        label.className = "files-changed-undone";
        label.textContent = "Undone";
        button.textContent = "Redo";
        button.addEventListener("click", async () => {
          button.disabled = true;
          error.textContent = "";
          try {
            await undoTurn(this.sessionId(), turn, true);
          } catch (err) {
            error.textContent = `Could not redo: ${reasonOf(err)}`;
            button.disabled = false;
          }
        });
        actions.append(label, button);
      } else {
        button.textContent = "Undo";
        button.addEventListener("click", () =>
          confirmUndo(entry.files, () => undoTurn(this.sessionId(), turn, false)),
        );
        actions.append(button);
      }
    }
  }
}

// Asks before an undo, naming every file it writes back; `run` posts it and
// rejects with the server's reason, shown in the dialog, which stays open.
function confirmUndo(files, run) {
  const opener = document.activeElement;
  const scrim = document.createElement("div");
  scrim.className = "dialog-scrim";
  const dialog = document.createElement("div");
  dialog.className = "confirm-dialog";
  dialog.setAttribute("role", "alertdialog");
  dialog.setAttribute("aria-modal", "true");
  dialog.setAttribute("aria-labelledby", "undo-dialog-title");
  dialog.setAttribute("aria-describedby", "undo-dialog-body");

  const heading = document.createElement("h2");
  heading.id = "undo-dialog-title";
  heading.className = "confirm-dialog-title";
  heading.textContent = "Undo this turn's changes?";
  const body = document.createElement("p");
  body.id = "undo-dialog-body";
  body.className = "confirm-dialog-body";
  body.textContent =
    files.length === 1
      ? "This file goes back to what it held before the turn. Redo puts the change back."
      : `These ${files.length} files go back to what they held before the turn. Redo puts the changes back.`;
  const list = document.createElement("ul");
  list.className = "undo-dialog-files";
  for (const path of files) {
    const item = document.createElement("li");
    item.textContent = path;
    list.appendChild(item);
  }
  const error = document.createElement("p");
  error.className = "confirm-dialog-error";
  error.setAttribute("role", "status");
  error.hidden = true;

  const actions = document.createElement("div");
  actions.className = "confirm-dialog-actions";
  const cancel = document.createElement("button");
  cancel.type = "button";
  cancel.className = "dialog-button";
  cancel.textContent = "Cancel";
  const confirm = document.createElement("button");
  confirm.type = "button";
  confirm.className = "dialog-button danger";
  confirm.textContent = "Undo";
  actions.append(cancel, confirm);
  dialog.append(heading, body, list, error, actions);
  scrim.appendChild(dialog);

  let pending = false;
  const close = () => {
    document.removeEventListener("keydown", onKey, true);
    scrim.remove();
    if (opener?.isConnected) opener.focus();
  };
  const onKey = (e) => {
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      if (!pending) close();
    } else if (e.key === "Tab") {
      const stops = [cancel, confirm];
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
    pending = true;
    confirm.disabled = true;
    cancel.disabled = true;
    error.hidden = true;
    try {
      await run();
      close();
    } catch (err) {
      pending = false;
      confirm.disabled = false;
      cancel.disabled = false;
      error.textContent = `Could not undo: ${reasonOf(err)}`;
      error.hidden = false;
      // The same click meets the same refusal until the files change.
      confirm.textContent = "Try again";
      cancel.focus();
    }
  });
  document.addEventListener("keydown", onKey, true);
  document.body.appendChild(scrim);
  cancel.focus();
}

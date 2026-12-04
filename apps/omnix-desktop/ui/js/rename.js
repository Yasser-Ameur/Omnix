// The one inline rename box the header title and a sidebar
// row both use. Enter saves, Escape cancels, leaving the box saves a
// changed title. A refused save keeps the box open with the server's own
// reason under it, so the title never flips back without a word.

// No maxLength: the server caps a title at 200 characters (code points),
// an input's maxLength counts UTF-16 units and would stop an emoji title at
// half that without a word. An over long title gets the server's own 400
// reason under the box.

// What a row is called wherever it is named, the header's title and
// rename box included: its title, else its capability, else its id.
export function rowTitle(row) {
  return row.title ?? row.capability ?? row.id;
}

// What a rename box opens with: the label, less the ellipsis a derived
// title ends in (`session_title` in apps/omnix/src/session.rs cuts the
// first line to 60 characters and adds one), so an edit never saves it.
// The row carries no longer text, and a renamed title of exactly that
// shape loses its ellipsis in the box too.
export function renameSeed(row) {
  const chars = [...rowTitle(row)];
  return chars.length === 61 && chars[60] === "…" ? chars.slice(0, 60).join("") : chars.join("");
}

// `onSave(title)` resolves once the server stored it and rejects with the
// reason otherwise; `onClose(saved)` runs once, with the saved title or
// null when nothing changed. `ignoreBlur()` lets a host that rebuilds its
// DOM under the box (the sidebar) keep a blur from ending the edit.
// `noteFitsBox` caps the note at the box's width (a sidebar row's note stays
// over the sidebar); otherwise it keeps base.css's own 320px cap.
export function inlineRename({
  original,
  className,
  onSave,
  onClose,
  ignoreBlur = () => false,
  noteFitsBox = false,
}) {
  const el = document.createElement("span");
  el.className = "rename-box";
  const input = document.createElement("input");
  input.type = "text";
  input.className = className;
  input.value = original;
  input.setAttribute("aria-label", "Session title");
  const note = document.createElement("span");
  note.className = "rename-note";
  note.id = `rename-note-${Math.random().toString(36).slice(2)}`;
  note.setAttribute("role", "alert");
  note.hidden = true;
  el.append(input, note);

  // Fixed, under the box, since both hosts clip their own overflow; it
  // follows the box every frame while shown, so a scroll or a reflow of the
  // list or the header never leaves it behind.
  const followBox = () => {
    if (note.hidden || !input.isConnected) return;
    const box = input.getBoundingClientRect();
    note.style.left = `${box.left}px`;
    note.style.top = `${box.bottom + 4}px`;
    if (noteFitsBox) note.style.maxWidth = `${Math.max(box.width, 160)}px`;
    requestAnimationFrame(followBox);
  };

  let state = "editing"; // then "saving", then "closed"
  const clearNote = () => {
    note.hidden = true;
    input.removeAttribute("aria-invalid");
    input.removeAttribute("aria-describedby");
  };
  const showNote = (words) => {
    note.textContent = words;
    note.hidden = false;
    followBox();
    input.setAttribute("aria-invalid", "true");
    input.setAttribute("aria-describedby", note.id);
    if (input.isConnected) input.focus();
  };
  // Enter on a blank title keeps the box open and says why; leaving the
  // box or Escape keeps the old title, as a cancel does.
  const finish = async (save, enter = false) => {
    if (state !== "editing") return;
    const title = input.value.trim();
    if (save && enter && !title) {
      showNote("A title cannot be empty.");
      return;
    }
    if (!save || !title || title === original) {
      state = "closed";
      onClose(null);
      return;
    }
    state = "saving";
    input.readOnly = true;
    try {
      await onSave(title);
      state = "closed";
      onClose(title);
    } catch (err) {
      state = "editing";
      input.readOnly = false;
      showNote(failureNote("rename", err));
    }
  };
  input.addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      finish(true, true);
    } else if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      finish(false);
    }
  });
  input.addEventListener("input", clearNote);
  // Leaving after a refusal gives up rather than asking the server again.
  input.addEventListener("blur", () => {
    if (!ignoreBlur()) finish(note.hidden);
  });
  input.addEventListener("click", (e) => e.stopPropagation());

  // Opens with the whole title selected and its start in view: a plain
  // select() scrolls a long title to its end.
  const open = () => {
    input.focus();
    input.setSelectionRange(0, input.value.length, "backward");
    input.scrollLeft = 0;
  };
  return { el, input, open, finish };
}

// The readable sentence of a failed call: the server's own `{error}` when
// it sent one (api.js's `reason`), else the error's own message.
export function reasonOf(err) {
  return err?.reason ?? String(err?.message ?? err);
}

// A failed call's note, as the rename box and the delete dialog word it:
// no OS error code, no repeated "could not", and a closing full stop.
export function failureNote(verb, err) {
  const why = reasonOf(err).replace(/\s*\(os error \d+\)$/, "");
  const words = /^could not\b/i.test(why)
    ? why[0].toUpperCase() + why.slice(1)
    : `Could not ${verb}: ${why}`;
  return words.replace(/\.?$/, ".");
}

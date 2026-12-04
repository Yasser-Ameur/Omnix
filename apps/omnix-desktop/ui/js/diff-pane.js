// The Codex review pane: the thread header's
// "+a -b" diff stat opens a right hand pane over the main grid, a file list
// off the session's own running `files_changed` tally (`Transcript.
// getFilesChanged`, the same rows the transcript's own "files changed" card
// builds from) and the selected file's diff, in its own two gutter render
// (`diffHunks` below). No colour beyond the four states (`--ok` added,
// `--danger` removed, `--ink-2` context) is used.
//
// Layout: the diff pane is the right column's third panel (rightcol.js),
// not its own grid column, so this module does not own the grid: it only
// shows or hides its own panel element and tells
// `onOpenChange(isOpen)` (rightcol.js) so the column itself opens or closes
// around it. The close control collapses it directly; Escape is handled by
// app.js's single, ordered handler (listening here too
// would close this pane and every
// other open overlay on one press instead of just the topmost).

import { countsKnown, diffStatChip, hunksFromDiffText, kindTag } from "./diff.js";

export class DiffPane {
  // `onOpenChange(isOpen)`, optional: fires whenever `open`/`close` change
  // this pane's own open state, so the caller can show or hide the column
  // that hosts it.
  constructor(paneEl, onOpenChange) {
    this.paneEl = paneEl;
    this.onOpenChange = onOpenChange ?? (() => {});
    this.fileListEl = paneEl.querySelector(".pane-file-list");
    this.diffEl = paneEl.querySelector(".pane-diff");
    // The selected file's name over its diff, so a diff never reads as
    // belonging to whichever list row happens to sit above it.
    this.diffTitleEl = document.createElement("div");
    this.diffTitleEl.className = "pane-diff-title";
    this.diffEl.before(this.diffTitleEl);
    this.files = [];
    this.selectedPath = null;
    this.isOpen = false;
    paneEl.querySelector(".pane-close").addEventListener("click", () => this.close());
  }

  // Opens the pane over `files` ({path, added, removed, diff}[], the shape
  // `Transcript.getFilesChanged` returns), selecting the first file, or
  // keeps the current selection if it is called again while already open.
  open(files) {
    this.setFiles(files);
    if (!this.isOpen) {
      this.isOpen = true;
      this.paneEl.hidden = false;
      this.onOpenChange(true);
    }
    if (this.selectedPath == null && this.files.length > 0) {
      this.select(this.files[0].path);
    }
    // A column too short for every panel scrolls; the pane just asked for
    // is the one brought into view.
    this.paneEl.scrollIntoView?.({ block: "nearest" });
  }

  close() {
    if (!this.isOpen) return;
    this.isOpen = false;
    this.paneEl.hidden = true;
    this.onOpenChange(false);
  }

  // Called whenever the session's own files_changed tally moves (app.js
  // wires this to the same `onFilesChanged` callback the thread header's
  // diff stat already uses), so an already open pane stays current without
  // the caller knowing whether it is open.
  refresh(files) {
    this.setFiles(files);
  }

  setFiles(files) {
    this.files = files ?? [];
    if (this.selectedPath != null && !this.files.some((f) => f.path === this.selectedPath)) {
      this.selectedPath = null;
    }
    this.renderFileList();
    if (this.selectedPath != null) {
      this.renderDiff();
    } else if (this.isOpen && this.files.length > 0) {
      this.select(this.files[0].path);
    } else {
      this.diffEl.textContent = "";
    }
  }

  select(path) {
    this.selectedPath = path;
    this.renderFileList();
    this.renderDiff();
  }

  renderFileList() {
    this.fileListEl.innerHTML = "";
    for (const file of this.files) {
      const row = document.createElement("li");
      row.className = "pane-file-row";
      row.tabIndex = 0;
      row.setAttribute("role", "button");
      if (file.path === this.selectedPath) row.setAttribute("aria-current", "true");
      const chip = document.createElement("span");
      chip.className = "path-chip";
      // Relative to the session's cwd (`relPath`, computed once by
      // `transcript.js` when the row is built, the one place that knows the
      // cwd), the absolute kept in `title` for whoever needs it.
      chip.textContent = file.relPath ?? file.path;
      chip.title = file.path;
      row.append(chip);
      // A count nobody measured (a Codex change with no diff)
      // shows none, as the files changed card does, and a counted file
      // whose net outcome is a delete names it after its counts, as the
      // card's row does.
      if (countsKnown(file)) row.append(diffStatChip(file.added, file.removed, "pane-file-counts"));
      if (!countsKnown(file) || file.kind === "delete") row.append(kindTag(file));
      const pick = () => this.select(file.path);
      row.addEventListener("click", pick);
      row.addEventListener("keydown", (e) => {
        if (e.key === "Enter" || e.key === " ") {
          e.preventDefault();
          pick();
        }
      });
      this.fileListEl.appendChild(row);
    }
    // The selected row stays in view, however short the list is. A row out
    // of view becomes the list's first row, so no row above it is left half
    // hidden under the pane's header; scrollIntoView's "nearest" put it at
    // the bottom and cut whichever row the list's height split at the top.
    // Only the list scrolls, never the column around it.
    const row = this.fileListEl.querySelector('[aria-current="true"]');
    if (row) {
      const list = this.fileListEl;
      const r = row.getBoundingClientRect();
      const l = list.getBoundingClientRect();
      if (r.top < l.top || r.bottom > l.top + list.clientHeight) list.scrollTop += r.top - l.top;
    }
  }

  renderDiff() {
    const file = this.files.find((f) => f.path === this.selectedPath);
    this.diffEl.innerHTML = "";
    this.diffTitleEl.textContent = file ? (file.relPath ?? file.path) : "";
    this.diffTitleEl.title = file?.path ?? "";
    if (!file) return;
    this.diffEl.appendChild(diffHunks(file.diff ?? ""));
  }
}

// Three lines of context around each hunk and a two column line
// number gutter (old, new), built from `diff.js`'s own windowing so the
// delegated Edit/Write diff (built client side, full context by
// construction) and apply_patch's own diff (whatever context it carried)
// are trimmed and numbered the same way. A second or later hunk gets its
// own `@@ ...@@` separator, the same marker a real unified diff uses.
function diffHunks(diff) {
  const frag = document.createDocumentFragment();
  const hunks = hunksFromDiffText(diff, 3);
  hunks.forEach((hunk, i) => {
    if (i > 0) {
      const sep = document.createElement("div");
      sep.className = "diff-hunk-header";
      sep.textContent = hunk.header;
      frag.appendChild(sep);
    }
    for (const line of hunk.lines) {
      const row = document.createElement("div");
      row.className = "diff-row";
      row.classList.add(line.type === "add" ? "is-add" : line.type === "del" ? "is-del" : "is-context");
      const oldNo = document.createElement("span");
      oldNo.className = "diff-gutter";
      oldNo.textContent = line.oldNo ?? "";
      const newNo = document.createElement("span");
      newNo.className = "diff-gutter";
      newNo.textContent = line.newNo ?? "";
      const text = document.createElement("span");
      text.className = "diff-text";
      const marker = line.type === "add" ? "+" : line.type === "del" ? "-" : " ";
      text.textContent = marker + line.text;
      row.append(oldNo, newNo, text);
      frag.appendChild(row);
    }
  });
  return frag;
}

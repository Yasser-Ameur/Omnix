// The popover menu behind the session actions (the header title's chevron
// and a sidebar row), the header's More menu and a project's
// filter menu: its items, the separator before a danger item, the arrow
// keys, its place on screen and focus back to the opener once it is
// dismissed. The titlebar's menu bar (titlebar.js) is its own widget.

import { copySessionId } from "./notice.js";

/// The session actions the header title's menu and a sidebar row's menu
/// both list, built once so the two never drift:
/// Rename, Fork, Copy session ID and Delete for session `id`, each disabled
/// when `id` is null (no session open). Fork is disabled too while
/// `running`, since the server refuses a whole fork of a running turn
/// (409), and says why on its second line.
export function sessionActions(id, running, { rename, fork, remove }) {
  const none = { disabled: !id, title: "No session is open" };
  return [
    { label: "Rename", ...none, run: rename },
    {
      label: "Fork",
      ...none,
      disabled: !id || running,
      hint: id && running ? "Wait for the turn to finish" : null,
      run: fork,
    },
    { label: "Copy session ID", ...none, run: () => copySessionId(id) },
    { label: "Delete", danger: true, ...none, run: remove },
  ];
}

/// `items` is `[{label, run, danger?, disabled?, title?, hint?}]`: a
/// disabled row says why in `hint`, on a second line and as its
/// description, or else in its `title` tooltip; a row with a `hint` never
/// shows its `title`. `close(restore)`
/// is the user's own close, `restore` asking it to focus the opener: a
/// picked item closes that way before it runs, so whatever it opens (the
/// rename box, the delete dialog) comes back to the opener, and Escape or
/// Tab close that way too.
export function buildMenu(items, { label, close }) {
  const dropdown = document.createElement("div");
  dropdown.className = "menu-dropdown";
  dropdown.setAttribute("role", "menu");
  dropdown.tabIndex = -1;
  if (label) dropdown.setAttribute("aria-label", label);
  for (const item of items) {
    if (item.danger) {
      const line = document.createElement("div");
      line.className = "menu-separator";
      line.setAttribute("role", "separator");
      dropdown.appendChild(line);
    }
    const b = document.createElement("button");
    b.type = "button";
    b.className = item.danger ? "menu-dropdown-row danger" : "menu-dropdown-row";
    b.setAttribute("role", "menuitem");
    b.tabIndex = -1;
    b.textContent = item.label;
    if (item.disabled) {
      b.disabled = true;
      // A disabled row may say why on a second line instead of
      // in a tooltip, which would repeat it on hover; the row's name stays
      // its label, and the reason is its description.
      if (item.hint) {
        const hint = document.createElement("span");
        hint.className = "menu-row-hint";
        hint.setAttribute("aria-hidden", "true");
        hint.textContent = item.hint;
        b.appendChild(hint);
        b.setAttribute("aria-description", item.hint);
      } else {
        b.title = item.title ?? "Not available yet";
      }
    } else {
      b.addEventListener("click", () => {
        close(true);
        item.run();
      });
    }
    dropdown.appendChild(b);
  }
  dropdown.addEventListener("keydown", (e) => {
    const rows = [...dropdown.querySelectorAll("[role=menuitem]:not(:disabled)")];
    const at = rows.indexOf(document.activeElement);
    if ((e.key === "ArrowDown" || e.key === "ArrowUp") && rows.length) {
      e.preventDefault();
      const step = e.key === "ArrowDown" ? 1 : -1;
      const from = at === -1 && step === -1 ? 0 : at;
      rows[(from + step + rows.length) % rows.length].focus();
    } else if ((e.key === "Home" || e.key === "End") && rows.length) {
      e.preventDefault();
      rows[e.key === "Home" ? 0 : rows.length - 1].focus();
    } else if (e.key === "Escape" || e.key === "Tab") {
      e.preventDefault();
      e.stopPropagation();
      close(true);
    }
  });
  return dropdown;
}

/// Places a menu already in the DOM (`position: fixed`) and focuses its
/// first live item. `at` is `{x, y}` for a right click, `{button}` for the
/// button that opened it, or `{under}` (a row) for the keyboard. One rule
/// at every width: below and left aligned to the anchor, flipped to end at
/// the anchor's right edge (or the pointer) only when it would leave the
/// window, and above it only when it would run off the bottom.
export function placeMenu(dropdown, at) {
  const box = dropdown.getBoundingClientRect();
  const anchor = at.button ?? at.under;
  let x;
  let y;
  if (anchor) {
    const rect = anchor.getBoundingClientRect();
    x = at.button ? rect.left : rect.left + 24;
    if (x + box.width > window.innerWidth - 4) x = rect.right - box.width;
    y = rect.bottom + 4;
    if (y + box.height > window.innerHeight - 4) y = rect.top - 4 - box.height;
  } else {
    x = at.x + box.width > window.innerWidth - 4 ? at.x - box.width : at.x;
    y = at.y + box.height > window.innerHeight - 4 ? at.y - box.height : at.y;
  }
  x = Math.max(4, Math.min(x, window.innerWidth - box.width - 4));
  y = Math.max(4, Math.min(y, window.innerHeight - box.height - 4));
  dropdown.style.left = `${x}px`;
  dropdown.style.top = `${y}px`;
  (dropdown.querySelector("[role=menuitem]:not(:disabled)") ?? dropdown).focus();
}

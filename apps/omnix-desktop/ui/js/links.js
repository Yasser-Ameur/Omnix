// An `omnix://open` link names a folder someone else chose,
// so nothing touches it (no session, no git, no launch.json) until the
// person reads its full path and says Open. Cancel, Escape and a click
// outside do nothing; Cancel is focused first. The same dialog shapes as
// `sandbox.js`'s unconfined confirm. One card shows at a time: a link that
// arrives while one is up waits its turn, shown once the first settles.
// While a card is up it owns the keyboard (`isLinkCardOpen`, app.js).

const waiting = [];
let showing = false;

export function isLinkCardOpen() {
  return showing;
}

// `source` "launch": a folder named on the command
// line rather than in an `omnix://` link, and the card says so.
export function confirmOpenFolder(path, open, source = "link") {
  waiting.push([path, open, source]);
  if (!showing) showNext();
}

function showNext() {
  const next = waiting.shift();
  showing = !!next;
  if (next) showCard(...next);
}

function showCard(path, open, source) {
  const asker = source === "launch" ? "A launch" : "A link";
  const opener = document.activeElement;
  const scrim = document.createElement("div");
  scrim.className = "dialog-scrim";
  const dialog = document.createElement("div");
  dialog.className = "confirm-dialog";
  dialog.setAttribute("role", "alertdialog");
  dialog.setAttribute("aria-modal", "true");
  dialog.setAttribute("aria-labelledby", "link-dialog-title");
  dialog.setAttribute("aria-describedby", "link-dialog-body");
  const heading = document.createElement("h2");
  heading.id = "link-dialog-title";
  heading.className = "confirm-dialog-title";
  heading.textContent = source === "launch" ? "Open a folder from a launch?" : "Open a folder from a link?";
  const body = document.createElement("p");
  body.id = "link-dialog-body";
  body.className = "confirm-dialog-body";
  body.textContent = `${asker} asks to open ${path}. Open it?`;
  const actions = document.createElement("div");
  actions.className = "confirm-dialog-actions";
  const cancel = document.createElement("button");
  cancel.type = "button";
  cancel.className = "dialog-button";
  cancel.textContent = "Cancel";
  const yes = document.createElement("button");
  yes.type = "button";
  yes.className = "dialog-button";
  yes.textContent = "Open";
  actions.append(cancel, yes);
  dialog.append(heading, body, actions);
  scrim.appendChild(dialog);
  // `next` false: the caller shows the next card once Open's work settles.
  const close = (next = true) => {
    document.removeEventListener("keydown", onKey, true);
    scrim.remove();
    if (opener?.isConnected) opener.focus();
    if (next) showNext();
  };
  const onKey = (e) => {
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      close();
    } else if (e.key === "Tab") {
      const stops = [cancel, yes];
      const at = stops.indexOf(document.activeElement);
      e.preventDefault();
      stops[(at + (e.shiftKey ? -1 : 1) + stops.length) % stops.length].focus();
    }
  };
  cancel.addEventListener("click", () => close());
  scrim.addEventListener("mousedown", (e) => {
    if (e.target === scrim) close();
  });
  yes.addEventListener("click", () => {
    close(false);
    Promise.resolve()
      .then(open)
      .finally(showNext);
  });
  document.addEventListener("keydown", onKey, true);
  document.body.appendChild(scrim);
  cancel.focus();
}

// The new session form: the folder the session
// opens in, its capability (the route its turns take, `default` unless
// changed) and, when the folder is in git, a `Work in a new worktree`
// switch, off by default, which makes `POST /sessions` give the session a
// git worktree of its own. Resolves `{capability, worktree}` on Create,
// null on Cancel or Escape; `worktree: true` in `options` (the composer's
// `/new --worktree`) starts the switch on.

import { gitInfo } from "./api.js";

export function askNewSession(cwd, options = {}) {
  return new Promise((resolve) => {
    const opener = document.activeElement;
    const scrim = document.createElement("div");
    scrim.className = "dialog-scrim";
    const dialog = document.createElement("form");
    dialog.className = "confirm-dialog new-session-dialog";
    dialog.setAttribute("role", "dialog");
    dialog.setAttribute("aria-modal", "true");
    dialog.setAttribute("aria-labelledby", "new-session-title");

    const heading = document.createElement("h2");
    heading.id = "new-session-title";
    heading.className = "confirm-dialog-title";
    heading.textContent = "New session";

    const folder = document.createElement("p");
    folder.className = "confirm-dialog-body new-session-folder";
    folder.textContent = cwd;
    folder.title = cwd;

    const capLabel = document.createElement("label");
    capLabel.className = "new-session-field";
    const capText = document.createElement("span");
    capText.textContent = "Capability";
    const capability = document.createElement("input");
    capability.type = "text";
    capability.value = "default";
    capability.spellcheck = false;
    capability.autocomplete = "off";
    capLabel.append(capText, capability);

    // The switch shows only once git says the folder is a checkout.
    const switchLabel = document.createElement("label");
    switchLabel.className = "new-session-switch";
    switchLabel.hidden = true;
    const worktree = document.createElement("input");
    worktree.type = "checkbox";
    worktree.setAttribute("role", "switch");
    worktree.checked = !!options.worktree;
    const switchText = document.createElement("span");
    switchText.className = "new-session-switch-text";
    switchText.textContent = "Work in a new worktree";
    const switchHint = document.createElement("span");
    switchHint.className = "new-session-hint";
    switchHint.textContent = "Its own branch and folder; Apply brings the work back.";
    switchLabel.append(worktree, switchText, switchHint);

    const actions = document.createElement("div");
    actions.className = "confirm-dialog-actions";
    const cancel = document.createElement("button");
    cancel.type = "button";
    cancel.className = "dialog-button";
    cancel.textContent = "Cancel";
    const create = document.createElement("button");
    create.type = "submit";
    create.className = "dialog-button primary";
    create.textContent = "Create";
    actions.append(cancel, create);

    dialog.append(heading, folder, capLabel, switchLabel, actions);
    scrim.appendChild(dialog);

    let done = false;
    const close = (value) => {
      if (done) return;
      done = true;
      document.removeEventListener("keydown", onKey, true);
      scrim.remove();
      if (opener?.isConnected) opener.focus?.();
      resolve(value);
    };
    const onKey = (e) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        close(null);
      }
    };
    cancel.addEventListener("click", () => close(null));
    scrim.addEventListener("mousedown", (e) => {
      if (e.target === scrim) close(null);
    });
    dialog.addEventListener("submit", (e) => {
      e.preventDefault();
      const cap = capability.value.trim();
      if (!cap) {
        capability.focus();
        return;
      }
      close({ capability: cap, worktree: !switchLabel.hidden && worktree.checked });
    });
    document.addEventListener("keydown", onKey, true);
    document.body.appendChild(scrim);
    capability.focus();
    capability.select();
    gitInfo(cwd)
      .then((info) => {
        if (!done && info?.branch) switchLabel.hidden = false;
      })
      .catch(() => {});
  });
}

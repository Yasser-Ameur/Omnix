// Sandbox (docs/omnix.md 4.10): the session header's sandbox chip,
// read off the row's `sandbox` ({mode, enforcement, reason}), the
// composer's `/sandbox <mode>`, and the dialog that asks before a session
// runs `unconfined`, its No focused first.

export const SANDBOX_MODES = ["read-only", "workspace-write", "unconfined"];

// The mode a word names, Codex's `danger-full-access` read as
// `unconfined`; null for any other word.
export function parseSandboxMode(word) {
  const w = (word ?? "").trim();
  if (w === "danger-full-access") return "unconfined";
  return SANDBOX_MODES.includes(w) ? w : null;
}

// The chip's text, tooltip and tone for a row's `sandbox`; null for a row
// that carries none (a server from before the field).
export function sandboxChip(sandbox) {
  if (!sandbox || typeof sandbox.mode !== "string") return null;
  const enforcement = sandbox.enforcement ?? "unknown";
  const text = `${sandbox.mode} · ${enforcement}`;
  return { text, title: sandbox.reason ? `${text}: ${sandbox.reason}` : text, enforcement };
}

// The notice a switch leaves: the mode and how much of it is enforced.
export function sandboxNotice(sandbox) {
  const chip = sandboxChip(sandbox);
  return chip ? `Sandbox: ${chip.text}` : "Sandbox switched";
}

// Asks before every command of the session runs with no sandbox; `run`
// posts the switch. No is focused first, Escape and a click outside keep
// the mode.
export function confirmUnconfined(run) {
  const opener = document.activeElement;
  const scrim = document.createElement("div");
  scrim.className = "dialog-scrim";
  const dialog = document.createElement("div");
  dialog.className = "confirm-dialog";
  dialog.setAttribute("role", "alertdialog");
  dialog.setAttribute("aria-modal", "true");
  dialog.setAttribute("aria-labelledby", "sandbox-dialog-title");
  dialog.setAttribute("aria-describedby", "sandbox-dialog-body");
  const heading = document.createElement("h2");
  heading.id = "sandbox-dialog-title";
  heading.className = "confirm-dialog-title";
  heading.textContent = "Run this session's commands unconfined?";
  const body = document.createElement("p");
  body.id = "sandbox-dialog-body";
  body.className = "confirm-dialog-body";
  body.textContent = "With no sandbox, a command may write anything you may and reach the network.";
  const actions = document.createElement("div");
  actions.className = "confirm-dialog-actions";
  const no = document.createElement("button");
  no.type = "button";
  no.className = "dialog-button";
  no.textContent = "No";
  const yes = document.createElement("button");
  yes.type = "button";
  yes.className = "dialog-button danger";
  yes.textContent = "Run unconfined";
  actions.append(no, yes);
  dialog.append(heading, body, actions);
  scrim.appendChild(dialog);
  const close = () => {
    document.removeEventListener("keydown", onKey, true);
    scrim.remove();
    if (opener?.isConnected) opener.focus();
  };
  const onKey = (e) => {
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      close();
    } else if (e.key === "Tab") {
      const stops = [no, yes];
      const at = stops.indexOf(document.activeElement);
      e.preventDefault();
      stops[(at + (e.shiftKey ? -1 : 1) + stops.length) % stops.length].focus();
    }
  };
  no.addEventListener("click", () => close());
  scrim.addEventListener("mousedown", (e) => {
    if (e.target === scrim) close();
  });
  yes.addEventListener("click", async () => {
    close();
    await run();
  });
  document.addEventListener("keydown", onKey, true);
  document.body.appendChild(scrim);
  no.focus();
}

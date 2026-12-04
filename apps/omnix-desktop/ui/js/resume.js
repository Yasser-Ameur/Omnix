// The resume warning (Claude Code 2.1.304's warning before resuming an
// inactive conversation): a send on a session whose row carries a
// `resume_warn_at` already past asks first, resume anyway or start fresh.
// The server decides which rows carry one (`[server] resume_warn_mins`,
// `resume_warn_tokens`, a `claude_code` or `codex` route); this is the
// client's half, the terminal's `tui/resume_warning.rs` runs the same
// cases (`resume_warning_cases.json`).

// The body of the session to start fresh in (the row's route and folder)
// when `row` says a send at `now` (unix seconds) should ask first, else
// null. The turn itself carries the mode and the pins.
export function resumeFresh(row, now) {
  const at = row?.resume_warn_at;
  if (!Number.isInteger(at) || now <= at) return null;
  // "?" is the row's placeholder for a log with no header.
  const capability = row.capability && row.capability !== "?" ? row.capability : "default";
  return { capability, cwd: row.cwd ?? null };
}

// The card: resolves "resume", "fresh" or null (Escape, a click outside).
// Resume anyway is not focused first, so an Enter typed on the way in
// cannot spend the limit; the choice covers this one send.
export function confirmResume() {
  return new Promise((resolve) => {
    const opener = document.activeElement;
    const scrim = document.createElement("div");
    scrim.className = "dialog-scrim";
    const dialog = document.createElement("div");
    dialog.className = "confirm-dialog";
    dialog.setAttribute("role", "alertdialog");
    dialog.setAttribute("aria-modal", "true");
    dialog.setAttribute("aria-labelledby", "resume-dialog-title");
    dialog.setAttribute("aria-describedby", "resume-dialog-body");
    const heading = document.createElement("h2");
    heading.id = "resume-dialog-title";
    heading.className = "confirm-dialog-title";
    heading.textContent = "Resume this idle conversation?";
    const body = document.createElement("p");
    body.id = "resume-dialog-body";
    body.className = "confirm-dialog-body";
    body.textContent =
      "It is large and has sat idle, so resuming re-sends it all and may use a big share of your five hour limit.";
    const actions = document.createElement("div");
    actions.className = "confirm-dialog-actions";
    const button = (label, cls) => {
      const b = document.createElement("button");
      b.type = "button";
      b.className = cls;
      b.textContent = label;
      return b;
    };
    const fresh = button("Start fresh", "dialog-button");
    const anyway = button("Resume anyway", "dialog-button danger");
    actions.append(anyway, fresh);
    dialog.append(heading, body, actions);
    scrim.appendChild(dialog);
    const done = (answer) => {
      document.removeEventListener("keydown", onKey, true);
      scrim.remove();
      if (opener?.isConnected) opener.focus();
      resolve(answer);
    };
    const onKey = (e) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        done(null);
      } else if (e.key === "Tab") {
        const stops = [fresh, anyway];
        const at = stops.indexOf(document.activeElement);
        e.preventDefault();
        stops[(at + (e.shiftKey ? -1 : 1) + stops.length) % stops.length].focus();
      }
    };
    anyway.addEventListener("click", () => done("resume"));
    fresh.addEventListener("click", () => done("fresh"));
    scrim.addEventListener("mousedown", (e) => {
      if (e.target === scrim) done(null);
    });
    document.addEventListener("keydown", onKey, true);
    document.body.appendChild(scrim);
    fresh.focus();
  });
}

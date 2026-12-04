// A short confirmation for an action that shows nothing else (Copy session
// ID), just above the composer: one polite live region, kept in the page
// so a screen reader hears each change, emptied (and so hidden) after 1.6 s.
// A failure (`{error: true}`, a refused fork) reads in `--danger` and stays
// 5 s, long enough to read a reason.
let el = null;
let timer = 0;
let frame = 0;

export function flash(text, { error = false } = {}) {
  if (!el) {
    el = document.createElement("div");
    el.className = "flash-notice";
    el.setAttribute("role", "status");
    document.body.appendChild(el);
  }
  el.textContent = "";
  clearTimeout(timer);
  cancelAnimationFrame(frame);
  // Just above the composer, centred on it: over the transcript's foot,
  // never on the composer's own controls. The CSS default (low and centred
  // on the window) stands when no composer is on screen.
  const composer = document.getElementById("composer")?.getBoundingClientRect();
  const onScreen = composer && composer.width > 0;
  el.style.left = onScreen ? `${composer.left + composer.width / 2}px` : "";
  el.style.bottom = onScreen ? `${window.innerHeight - composer.top + 16}px` : "";
  // Written a frame later, so a region created just now still announces it.
  frame = requestAnimationFrame(() => {
    el.classList.toggle("is-error", error);
    el.textContent = text;
    timer = setTimeout(() => (el.textContent = ""), error ? 5000 : 1600);
  });
}

// Clears a flash still on screen or about to be written, for a view that
// covers the one it spoke about (Settings).
export function dismissFlash() {
  clearTimeout(timer);
  cancelAnimationFrame(frame);
  if (el) el.textContent = "";
}

// Copies a session id and says so.
export function copySessionId(id) {
  if (!id || !navigator.clipboard) return;
  navigator.clipboard.writeText(id).then(
    () => flash("Copied session ID"),
    () => flash("Could not copy the session ID"),
  );
}

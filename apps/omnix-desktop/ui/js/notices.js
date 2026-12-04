// The app's own notices list: one card per native toast the
// app raised, since the notification plugin keeps the toast's click to
// itself on Windows (`tauri-plugin-notification` 2.4 drops `notify-rust`'s
// handle), so a click on the toast can never open its session. Each card
// names the session, as the toast did, with "Jump to it" opening it and
// Dismiss dropping the card; Escape dismisses the newest (app.js's one
// Escape handler), and a session opened by any route or deleted takes its
// cards with it. The newest is on top, under the session header; five at
// most stay, and a full list lets a routine's card go before a decision's.
// A toast about the session on screen leaves no card while the window has
// focus: its transcript already shows what the toast said (app.js).

const MAX = 5;

export class NoticesList {
  // `onJump(sessionId)` opens the session.
  constructor(onJump) {
    this.onJump = onJump;
    this.el = document.createElement("section");
    this.el.className = "notices-list";
    this.el.setAttribute("aria-label", "Notifications");
    this.el.hidden = true;
    document.body.appendChild(this.el);
    // The header's height moves with the window and its own content.
    window.addEventListener("resize", () => this.place());
    const header = document.getElementById("header");
    if (header && globalThis.ResizeObserver) new ResizeObserver(() => this.place()).observe(header);
  }

  // `{kind, session, title, body}`, what `events.rs` emits beside each
  // toast (`notify::notice`).
  add({ kind, session, title, body }) {
    if (!session) return;
    const item = document.createElement("div");
    item.className = "notice-item";
    item.setAttribute("role", "status");
    item.dataset.session = session;
    item.dataset.kind = kind ?? "";
    const text = document.createElement("div");
    text.className = "notice-text";
    const strong = document.createElement("strong");
    strong.textContent = title ?? "";
    const line = document.createElement("span");
    line.textContent = body ?? "";
    text.append(strong, line);
    const jump = button("Jump to it", "notice-jump", () => {
      this.remove(item);
      this.onJump(session);
    });
    const dismiss = button("Dismiss", "notice-dismiss", () => this.remove(item));
    dismiss.textContent = "×";
    item.append(text, jump, dismiss);
    this.el.prepend(item);
    while (this.el.children.length > MAX) evict(this.el);
    this.place();
    this.el.hidden = false;
    return item;
  }

  // Every card about `session` goes: it was opened or deleted.
  drop(session) {
    for (const item of [...this.el.children]) if (item.dataset.session === session) item.remove();
    this.el.hidden = this.el.children.length === 0;
  }

  // Escape's layer: `true` when a card was there to dismiss.
  dismissNewest() {
    const newest = this.el.firstElementChild;
    if (!newest) return false;
    this.remove(newest);
    return true;
  }

  remove(item) {
    item.remove();
    this.el.hidden = this.el.children.length === 0;
  }

  // Just under the session header, clear of its right hand controls.
  place() {
    const header = document.getElementById("header")?.getBoundingClientRect();
    if (header && header.height > 0) this.el.style.top = `${header.bottom + 8}px`;
  }
}

// The oldest routine card, else the oldest that is not a decision, else
// the oldest of all.
function evict(list) {
  const oldestFirst = [...list.children].reverse();
  const pick =
    oldestFirst.find((i) => i.dataset.kind === "routine") ??
    oldestFirst.find((i) => i.dataset.kind !== "park") ??
    oldestFirst[0];
  pick.remove();
}

function button(label, className, onClick) {
  const b = document.createElement("button");
  b.type = "button";
  b.className = className;
  b.textContent = label;
  b.setAttribute("aria-label", label);
  b.addEventListener("click", onClick);
  return b;
}

// Settings > Remote (docs/omnix-desktop.md "Remote
// control"): the switch for `omnix serve`'s phone listener, the pairing QR
// drawn in the page (`qr.js`), the certificate's fingerprint, the confirm
// card a scanned code raises (`Pair <name>?`, with the approve checkbox
// unticked), and the paired phones with Revoke and Revoke all. Everything
// shown is `GET /remote`, asked again every second while a code is shown
// or a phone waits, every five otherwise, until the pane leaves the page.

import * as api from "./api.js";
import { el, grouped } from "./pair.js";
import { qrSvg } from "./qr.js";
import { reasonOf } from "./rename.js";
import { button, controlRow, displayRow } from "./settings-panes.js";

// The warning above the switch, `ssh -L` set as the command it is.
export const WARNING = [
  "A paired phone reads every session here and, with steer, runs turns that use this machine's tools; " +
    "with approve, it answers their approvals. Pair only your own phone. Reach it on your own network, or through ",
  { code: "ssh -L" },
  ", Tailscale or WireGuard; never forward this port on your router.",
];

// The seconds a shown code has left, from the moment it was made.
export function secondsLeft(code, now = Date.now()) {
  return Math.max(0, Math.ceil((code.madeAt + code.expires_in * 1000 - now) / 1000));
}

// `1:05`.
export function clock(seconds) {
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
}

// A unix time as a short local date, or `never`.
export function seenText(unix, now = Date.now()) {
  if (!unix) return "never";
  const ago = Math.max(0, Math.round((now - unix * 1000) / 1000));
  if (ago < 120) return "just now";
  if (ago < 3600) return `${Math.floor(ago / 60)} min ago`;
  if (ago < 86400) return `${Math.floor(ago / 3600)} h ago`;
  return new Date(unix * 1000).toLocaleDateString("en-GB", { day: "numeric", month: "short", year: "numeric" });
}

// What a scope lets the phone do, in words.
export function scopeText(scope) {
  const can = [];
  if (scope?.includes("read")) can.push("Read");
  if (scope?.includes("steer")) can.push("steer");
  if (scope?.includes("approve")) can.push("approve");
  return can.join(", ") || "Nothing";
}

export async function renderRemote(el) {
  const pane = new RemotePane(el);
  await pane.refresh();
  return pane;
}

export class RemotePane {
  constructor(root) {
    this.root = root;
    this.code = null;
    this.timer = null;
    this.ticker = null;
    this.busy = false;
    root.classList.add("remote-pane");
    this.warning = el("p", "settings-note remote-warning");
    for (const part of WARNING) this.warning.append(typeof part === "string" ? part : el("code", null, part.code));
    // The switch, the address and the fingerprint share one card, as
    // Providers frames each of its groups.
    this.card = el("section", "settings-card remote-card");
    this.switchRow = controlRow("Remote control");
    this.switch = el("input", "settings-switch");
    this.switch.type = "checkbox";
    this.switch.setAttribute("aria-label", "Remote control");
    this.switch.addEventListener("change", () => this.toggle());
    this.switchRow.appendChild(this.switch);
    this.facts = el("div", "remote-facts");
    this.card.append(this.switchRow, this.facts);
    this.out = el("p", "settings-note");
    this.out.setAttribute("role", "status");
    this.body = el("div", "remote-body");
    root.append(this.warning, this.card, this.out, this.body);
  }

  alive() {
    return this.root.isConnected;
  }

  say(text, error = false) {
    this.out.textContent = text;
    this.out.classList.toggle("is-error", error);
  }

  async refresh() {
    try {
      this.state = await api.remoteState();
    } catch (err) {
      this.say(`Remote control did not load: ${reasonOf(err)}`, true);
      return;
    }
    this.draw();
    this.schedule();
  }

  // The next ask: soon while something is changing on another device.
  schedule() {
    clearTimeout(this.timer);
    if (!this.alive()) return;
    const quick = (this.code && secondsLeft(this.code) > 0) || (this.state?.pending ?? []).length > 0;
    this.timer = setTimeout(() => {
      if (this.alive()) this.refresh();
    }, quick ? 1000 : 5000);
  }

  async toggle() {
    const on = this.switch.checked;
    this.switch.setAttribute("aria-busy", "true");
    try {
      this.state = await api.setRemote(on);
      if (!on) this.code = null;
      this.say("");
    } catch (err) {
      this.switch.checked = !on;
      this.say(reasonOf(err), true);
    } finally {
      this.switch.removeAttribute("aria-busy");
    }
    this.draw();
    this.schedule();
  }

  async showCode() {
    try {
      const code = await api.startPairing();
      this.code = { ...code, madeAt: Date.now() };
      this.say("");
    } catch (err) {
      this.say(reasonOf(err), true);
    }
    this.draw();
    this.schedule();
  }

  async answer(pending, allow, approve, card) {
    if (this.busy) return;
    this.busy = true;
    for (const b of card.querySelectorAll("button")) b.setAttribute("aria-disabled", "true");
    try {
      await api.confirmPair(pending.id, allow, approve);
      if (allow) this.code = null;
      this.say(allow ? `Paired ${pending.name}.` : `Refused ${pending.name}.`);
    } catch (err) {
      this.say(reasonOf(err), true);
    } finally {
      this.busy = false;
    }
    await this.refresh();
  }

  async revoke(device) {
    try {
      await api.revokeDevice(device.id);
      this.say(`Revoked ${device.name}; its open streams closed.`);
    } catch (err) {
      this.say(reasonOf(err), true);
    }
    await this.refresh();
  }

  async revokeAll() {
    try {
      const done = await api.revokeAllDevices();
      const n = done?.revoked?.length ?? 0;
      this.say(n === 1 ? "Revoked 1 phone." : `Revoked ${n} phones.`);
    } catch (err) {
      this.say(reasonOf(err), true);
    }
    await this.refresh();
  }

  draw() {
    const s = this.state ?? {};
    this.switch.checked = !!s.enabled;
    this.body.innerHTML = "";
    this.facts.innerHTML = "";
    clearInterval(this.ticker);
    if (s.error) this.facts.appendChild(el("p", "settings-note is-error", s.error));
    if (s.enabled) {
      this.facts.appendChild(displayRow("Address", s.url ?? ""));
      if (s.fingerprint) {
        const fp = displayRow("Certificate", grouped(s.fingerprint));
        fp.querySelector(".row-value").classList.add("remote-fingerprint");
        this.facts.appendChild(fp);
      } else {
        this.facts.appendChild(
          el("p", "settings-note", "Plain HTTP on a tunnel's address: the tunnel carries the encryption."),
        );
      }
      for (const pending of s.pending ?? []) this.body.appendChild(this.confirmCard(pending));
      this.body.appendChild(this.codeBlock());
    }
    this.body.appendChild(this.devices(s.devices ?? []));
  }

  codeBlock() {
    const wrap = el("section", "remote-code");
    const left = this.code ? secondsLeft(this.code) : 0;
    if (!this.code || left === 0) {
      if (this.code) wrap.appendChild(el("p", "settings-note", "That code expired. Show a new one to pair a phone."));
      wrap.appendChild(button("Show pairing code", () => this.showCode()));
      return wrap;
    }
    const qr = el("div", "remote-qr");
    qr.appendChild(qrSvg(this.code.url, { label: "Pairing QR code", ink: "var(--qr-ink)", paper: "var(--qr-paper)" }));
    const side = el("div", "remote-code-side");
    side.append(
      el("p", "remote-code-title", "Scan with the phone's camera"),
      el(
        "p",
        "settings-note",
        "The code works once. The phone then asks to pair, and nothing is shared until you confirm it here.",
      ),
    );
    const timer = el("p", "remote-code-timer");
    const tick = () => {
      const now = secondsLeft(this.code);
      timer.textContent = `Expires in ${clock(now)}`;
      if (now === 0) this.draw();
    };
    tick();
    this.ticker = setInterval(() => (this.alive() ? tick() : clearInterval(this.ticker)), 1000);
    side.append(timer, button("Hide", () => ((this.code = null), this.draw())));
    wrap.append(qr, side);
    return wrap;
  }

  confirmCard(pending) {
    const card = el("section", "settings-card remote-confirm");
    card.setAttribute("role", "alertdialog");
    card.setAttribute("aria-label", `Pair ${pending.name}?`);
    card.append(
      el("p", "remote-confirm-title", `Pair ${pending.name}?`),
      el("p", "settings-note", `It scanned the code from ${pending.ip}. It will read your sessions and can steer them.`),
    );
    const label = el("label", "remote-approve");
    const approve = el("input");
    approve.type = "checkbox";
    approve.checked = false;
    label.append(approve, el("span", null, "Let it answer approvals too"));
    const actions = el("div", "settings-actions");
    actions.append(
      button("Pair", () => this.answer(pending, true, approve.checked, card), "dialog-button remote-pair"),
      button("Refuse", () => this.answer(pending, false, false, card)),
    );
    card.append(label, actions);
    return card;
  }

  devices(list) {
    const wrap = el("div", "remote-devices-wrap");
    wrap.appendChild(el("h3", "settings-subhead", "Paired phones"));
    if (!list.length) {
      wrap.appendChild(el("p", "settings-note", "No phone is paired."));
      return wrap;
    }
    const table = el("table", "settings-table remote-devices");
    const head = table.createTHead().insertRow();
    for (const label of ["Phone", "Can", "Last seen", ""]) {
      const th = document.createElement("th");
      th.textContent = label;
      head.appendChild(th);
    }
    const body = table.createTBody();
    for (const d of list) {
      const tr = body.insertRow();
      tr.insertCell().textContent = d.name;
      tr.insertCell().textContent = scopeText(d.scope);
      tr.insertCell().textContent = seenText(d.last_seen);
      const act = tr.insertCell();
      act.appendChild(button("Revoke", () => this.revoke(d)));
    }
    wrap.append(table, button("Revoke all", () => this.revokeAll(), "dialog-button danger remote-revoke-all"));
    return wrap;
  }
}

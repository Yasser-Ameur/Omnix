// The phone's side of remote control (docs/omnix.md
// 4.10 "Remote"): this same page, served by `omnix serve`'s remote
// listener, is the phone client. Three jobs, none of them in the app:
//
// - `/pair#fp=<sha256>&code=<code>` (the desktop's QR): drops the code from
//   the address bar, shows the certificate's fingerprint to compare, posts
//   the code with the phone's name, waits for the desktop's confirm and
//   keeps the token in this origin's `localStorage`, never in a URL, then
//   opens the sessions list.
// - A page the remote listener served with no token says how to pair.
// - A paired phone shows a Web Notification while the page is open when a
//   session starts waiting on an approval. Push to a closed browser needs a
//   push service, which is a third party, so it is not offered.
//
// `api.js` reads `phone()` to send the token in the `Authorization` header
// of every call, the streams included (a `fetch` stream, since an
// `EventSource` cannot set a header).

const KEY = "omnix.phone";
const params = new URLSearchParams(location.search);
const inApp = typeof window.__TAURI__ !== "undefined";
const devHarness = params.has("port");
// The remote listener serves this page over http(s); the app and the dev
// harness reach their server another way.
const served = !inApp && !devHarness && /^https?:$/.test(location.protocol);

// The QR's page: it pairs, whatever this browser held before.
export const pairingPage = served && location.pathname === "/pair";

// `{token, device, name, scope}` once paired, else null; none on the
// pairing page, so an old token never drives the app behind it.
export function phone() {
  if (!served || pairingPage) return null;
  try {
    const kept = JSON.parse(localStorage.getItem(KEY) ?? "null");
    return kept && typeof kept.token === "string" ? kept : null;
  } catch {
    return null;
  }
}

// Whether this page is a phone that has not paired yet: the app must not
// boot behind the pairing panel.
export const unpaired = served && !phone();

// The dev harness's `?phone=1` draws the phone layout against the fake
// server, for the 390 px proof shots.
export const phoneLayout = !!phone() || (devHarness && params.get("phone") === "1");

if (phoneLayout) {
  document.documentElement.classList.add("phone");
  // The visible height, so the composer rides above the keyboard; set on
  // the next frame and only when it moved.
  const vv = window.visualViewport;
  if (vv) {
    let queued = false;
    let last = null;
    const fit = () => {
      queued = false;
      const h = `${Math.round(vv.height)}px`;
      if (h === last) return;
      last = h;
      document.documentElement.style.setProperty("--phone-vh", h);
    };
    const ask = () => {
      if (!queued) {
        queued = true;
        requestAnimationFrame(fit);
      }
    };
    vv.addEventListener("resize", ask);
    fit();
  }
  // The sessions list covers the screen: picking a session closes it.
  document.addEventListener("click", (e) => {
    const row = e.target.closest?.("#sidebar .session-row");
    if (row) document.getElementById("shell")?.classList.add("sidebar-collapsed");
  });
}

// A 401 from the server: the pairing was revoked or expired. The token is
// dropped and the page shows how to pair again.
export function forgetPhone() {
  try {
    localStorage.removeItem(KEY);
  } catch {
    // Storage refused: the reload still shows the not paired panel once
    // the server refuses the token again.
  }
  location.replace("/");
}

// The phone's name as the desktop's confirm card shows it: the device model
// an Android browser puts in its user agent, else the platform.
export function guessName(ua = navigator.userAgent) {
  const android = /Android[^;)]*;\s*([^;)]+?)(?:\s+Build\/[^;)]*)?\)/.exec(ua);
  if (android && !/^(K|wv)$/.test(android[1].trim())) return android[1].trim().slice(0, 64);
  if (/iPhone/.test(ua)) return "iPhone";
  if (/iPad/.test(ua)) return "iPad";
  if (/Android/.test(ua)) return "Android phone";
  return "Phone";
}

// `ab01ff...` as `AB:01:FF:...`, as a browser's certificate viewer shows
// it; a line breaks only between four byte groups (a zero width space
// follows every fourth colon), so the lines line up. The desktop's pane
// shows it the same way.
const ZWSP = String.fromCharCode(0x200b);

export function grouped(hex) {
  const bytes = (hex.match(/.{1,2}/g) ?? []).map((p) => p.toUpperCase());
  return bytes.map((b, i) => (i === bytes.length - 1 ? b : i % 4 === 3 ? `${b}:${ZWSP}` : `${b}:`)).join("");
}

// The fragment's `fp` and `code`.
export function readFragment(hash = location.hash) {
  const f = new URLSearchParams(hash.replace(/^#/, ""));
  return { fp: f.get("fp"), code: f.get("code") };
}

// A small element, shared with `settings-remote.js`.
export function el(tag, cls, text) {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (text != null) e.textContent = text;
  return e;
}

function panel() {
  document.documentElement.classList.add("pairing");
  const page = el("main", "pair-page");
  page.id = "pair-page";
  const card = el("section", "pair-card");
  page.appendChild(card);
  document.body.appendChild(page);
  return card;
}

async function postJson(path, body) {
  const resp = await fetch(path, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  });
  let data = null;
  try {
    data = await resp.json();
  } catch {
    data = null;
  }
  return { status: resp.status, data };
}

// Waits on `GET /pair/{id}` until the desktop answers: the token, or why
// there is none.
export async function waitForConfirm(id, fetchImpl = fetch) {
  for (;;) {
    const resp = await fetchImpl(`/pair/${encodeURIComponent(id)}`);
    if (resp.status === 408) continue;
    let data = null;
    try {
      data = await resp.json();
    } catch {
      data = null;
    }
    if (resp.status === 200 && data?.token) return { ok: true, data };
    return { ok: false, error: data?.error ?? `the server answered ${resp.status}` };
  }
}

function drawPairing() {
  const { fp, code } = readFragment();
  // The code is spent once posted; it never stays in the address bar or
  // the history.
  history.replaceState(null, "", "/pair");
  const card = panel();
  card.append(el("h1", "pair-title", "Pair this phone with Omnix"));
  if (!code) {
    card.append(
      el("p", "pair-text", "This link has no pairing code. Show a new QR code in Omnix on the desktop, Settings > Remote, and scan it."),
    );
    return;
  }
  if (fp) {
    card.append(
      el("p", "pair-text", "Check that this fingerprint matches the certificate your browser showed and the one under the QR code on the desktop:"),
      el("p", "pair-fingerprint", grouped(fp)),
    );
  } else {
    card.append(el("p", "pair-text", "This connection has no TLS of its own: use it only through ssh, Tailscale or WireGuard."));
  }
  const label = el("label", "pair-label", "Name this phone");
  const name = el("input", "pair-name");
  name.type = "text";
  name.maxLength = 64;
  name.value = guessName();
  name.autocomplete = "off";
  label.appendChild(name);
  const go = el("button", "pair-button", "Pair");
  go.type = "button";
  const status = el("p", "pair-status");
  status.setAttribute("role", "status");
  card.append(label, go, status);
  go.addEventListener("click", async () => {
    if (go.getAttribute("aria-busy") === "true") return;
    go.setAttribute("aria-busy", "true");
    go.setAttribute("aria-disabled", "true");
    // Asked on the person's own tap, the only time a browser lets a page
    // ask; a refusal only means no notifications.
    if (typeof Notification !== "undefined" && Notification.permission === "default") {
      Notification.requestPermission().catch(() => {});
    }
    status.classList.remove("is-error");
    status.textContent = "Sending the code…";
    try {
      const posted = await postJson("/pair", { code, name: name.value.trim() || guessName() });
      if (posted.status !== 200 || !posted.data?.pending) {
        throw new Error(posted.data?.error ?? `the server answered ${posted.status}`);
      }
      status.textContent = `Confirm "${name.value.trim() || guessName()}" on the desktop.`;
      const answer = await waitForConfirm(posted.data.pending);
      if (!answer.ok) throw new Error(answer.error);
      localStorage.setItem(KEY, JSON.stringify(answer.data));
      status.textContent = "Paired.";
      location.replace("/");
    } catch (err) {
      status.classList.add("is-error");
      status.textContent = `Not paired: ${err.message}`;
      go.removeAttribute("aria-busy");
      go.removeAttribute("aria-disabled");
    }
  });
}

function drawNotPaired() {
  const card = panel();
  card.append(
    el("h1", "pair-title", "This phone is not paired"),
    el(
      "p",
      "pair-text",
      "Open Omnix on the desktop, go to Settings > Remote, turn remote control on and scan the QR code with this phone.",
    ),
  );
}

if (pairingPage) drawPairing();
else if (unpaired) drawNotPaired();

// Sessions that already waited when the page learned of them, so a reload
// does not ring for every old park.
const waiting = new Set();
let primed = false;

// A firehose row: rings once when a session starts waiting on an approval,
// while the page is open, if the person allowed notifications.
export function noteRow(row, ring = ringNow) {
  if (!row?.id) return;
  const awaiting = !!row.awaiting;
  const was = waiting.has(row.id);
  if (awaiting) waiting.add(row.id);
  else waiting.delete(row.id);
  if (awaiting && !was && primed) ring(row);
  if (!awaiting) clearMark();
}

// The first `session.list`: what already waits is known, not new.
export function noteList(rows) {
  waiting.clear();
  for (const row of rows ?? []) if (row?.awaiting) waiting.add(row.id);
  primed = true;
}

function ringNow(row) {
  const title = row.title || "A session";
  let shown = false;
  if (typeof Notification !== "undefined" && Notification.permission === "granted") {
    try {
      const n = new Notification("Omnix needs your approval", {
        body: `${title} is waiting for an answer.`,
        tag: `omnix-approval-${row.id}`,
      });
      n.onclick = () => {
        window.focus();
        n.close();
      };
      shown = true;
    } catch {
      // Android Chrome takes page notifications only through a service
      // worker, which a self signed certificate cannot register.
    }
  }
  if (!shown) {
    // The fallback the page always has: a buzz, and the tab's title.
    navigator.vibrate?.(200);
    if (!document.title.startsWith("(!) ")) document.title = `(!) ${document.title}`;
  }
}

// The title mark goes once nothing waits.
export function clearMark() {
  if (waiting.size === 0) document.title = document.title.replace(/^\(!\) /, "");
}

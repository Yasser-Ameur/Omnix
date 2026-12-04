// The Settings page's sections that read the server or the desktop's own
// settings file: Notifications, Voice, Keyboard
// shortcuts, Providers, Permissions, Hooks, Usage and About. Each draws
// into the element it is handed; Settings hands a fresh one per render, so
// an answer that lands after the person moved on draws into nothing shown.

import * as api from "./api.js";
import { markElement, railMark } from "./marks.js";
import { reasonOf } from "./rename.js";
import { confirmUnconfined, SANDBOX_MODES, sandboxChip } from "./sandbox.js";
import { openExternalLink, parseMarkdownBlocks, renderMarkdownBlock } from "./transcript.js";
import {
  APP_SHORTCUTS,
  costText,
  dictationRows,
  hookRow,
  hookState,
  keyStoredText,
  permissionRows,
  providerName,
  providerStatus,
  scopeName,
  shortcutFromEvent,
  trustedAt,
  unwrapMarkdown,
  usageTable,
} from "./settings-model.js";

// Settings > Remote lives in its own file.
export { renderRemote } from "./settings-remote.js";
// Settings > MCP servers lives in its own file.
export { renderMcp } from "./settings-mcp.js";
// Settings > Mods lives in its own file.
export { renderMods } from "./settings-mods.js";

// --- the page's own small parts ---

export function displayRow(label, value) {
  const row = document.createElement("div");
  row.className = "settings-display-row";
  const l = document.createElement("span");
  l.className = "row-label";
  l.textContent = label;
  const v = document.createElement("span");
  v.className = "row-value";
  v.textContent = value;
  row.append(l, v);
  return row;
}

export function controlRow(label) {
  const row = document.createElement("div");
  row.className = "settings-control-row";
  const l = document.createElement("span");
  l.textContent = label;
  row.appendChild(l);
  return row;
}

// `options` is `[value, ...]` or `[{value, label}, ...]`.
export function segmented(options, active, onChange) {
  const wrap = document.createElement("div");
  wrap.className = "segmented";
  for (const opt of options) {
    const value = typeof opt === "string" ? opt : opt.value;
    const label = typeof opt === "string" ? opt : opt.label;
    const btn = document.createElement("button");
    btn.type = "button";
    btn.textContent = label;
    btn.setAttribute("aria-pressed", String(value === active));
    btn.addEventListener("click", () => {
      onChange(value);
      for (const sib of wrap.children) sib.setAttribute("aria-pressed", String(sib === btn));
    });
    wrap.appendChild(btn);
  }
  return wrap;
}

export function button(label, onClick, cls = "dialog-button") {
  const b = document.createElement("button");
  b.type = "button";
  b.className = cls;
  b.textContent = label;
  b.addEventListener("click", onClick);
  return b;
}

// A line under a control: what an action did, or why it did not.
export function note(text = "", error = false) {
  const p = document.createElement("p");
  p.className = error ? "settings-note is-error" : "settings-note";
  p.textContent = text;
  return p;
}

function say(el, text, error = false) {
  el.textContent = text;
  el.classList.toggle("is-error", error);
}

function card(title, sub = null) {
  const c = document.createElement("section");
  c.className = "settings-card";
  const head = document.createElement("div");
  head.className = "settings-card-head";
  const t = document.createElement("span");
  t.className = "settings-card-title";
  if (title instanceof Node) t.appendChild(title);
  else t.textContent = title;
  head.appendChild(t);
  if (sub) {
    const s = document.createElement("span");
    s.className = "settings-card-sub";
    s.textContent = sub;
    head.appendChild(s);
  }
  c.appendChild(head);
  return c;
}

function heading(text) {
  const h = document.createElement("h3");
  h.className = "settings-subhead";
  h.textContent = text;
  return h;
}

// Runs `work` with `btn` busy, saying the outcome in `out`.
async function busy(btn, out, work) {
  btn.setAttribute("aria-busy", "true");
  btn.disabled = true;
  try {
    await work();
  } catch (err) {
    say(out, reasonOf(err), true);
  } finally {
    btn.removeAttribute("aria-busy");
    btn.disabled = false;
  }
}

async function load(el, what, fetch) {
  try {
    return await fetch();
  } catch (err) {
    el.appendChild(note(`${what} did not load: ${reasonOf(err)}`, true));
    return null;
  }
}

// --- Notifications ---

const NOTIFY_ROWS = [
  ["park", "A session waits for a decision"],
  ["turn_end", "A turn ends"],
  ["child_done", "A child agent finishes"],
  ["routine", "A routine runs"],
];

export async function renderNotifications(el) {
  let saved = await load(el, "The notification settings", () => api.desktopSettings());
  if (!saved) return;
  el.appendChild(note("Shown as a system notification while the Omnix window is not focused."));
  const out = note();
  for (const [key, label] of NOTIFY_ROWS) {
    const row = controlRow(label);
    const sw = document.createElement("input");
    sw.type = "checkbox";
    sw.className = "settings-switch";
    sw.checked = !!saved.notifications?.[key];
    sw.setAttribute("aria-label", label);
    sw.dataset.notify = key;
    sw.addEventListener("change", async () => {
      sw.setAttribute("aria-busy", "true");
      try {
        saved = await api.setDesktopSettings({ notifications: { ...saved.notifications, [key]: sw.checked } });
        say(out, "");
      } catch (err) {
        sw.checked = !sw.checked;
        say(out, reasonOf(err), true);
      } finally {
        sw.removeAttribute("aria-busy");
      }
    });
    row.appendChild(sw);
    el.appendChild(row);
  }
  el.appendChild(out);
}

// --- General: the app's own life ---

const APP_LIFE_ROWS = [
  ["close_to_tray", "Close to the tray", "The close button hides the window; the tray icon brings it back and its Quit quits."],
  ["start_at_login", "Start at login", "Windows starts Omnix when you sign in."],
];

export async function renderAppLife(el) {
  let saved = await load(el, "The app settings", () => api.desktopSettings());
  if (!saved) return;
  const out = note();
  for (const [key, label, help] of APP_LIFE_ROWS) {
    const row = controlRow(label);
    row.title = help;
    const sw = document.createElement("input");
    sw.type = "checkbox";
    sw.className = "settings-switch";
    sw.checked = !!saved[key];
    sw.setAttribute("aria-label", label);
    sw.dataset.appLife = key;
    sw.addEventListener("change", async () => {
      sw.setAttribute("aria-busy", "true");
      try {
        saved = await api.setAppLife({ [key]: sw.checked });
        say(out, "");
      } catch (err) {
        sw.checked = !sw.checked;
        say(out, reasonOf(err), true);
      } finally {
        sw.removeAttribute("aria-busy");
      }
    });
    row.appendChild(sw);
    el.appendChild(row);
  }
  el.appendChild(out);
}

// --- Voice ---

export async function renderVoice(el, ctx) {
  const [doc, desk] = await Promise.all([
    load(el, "The dictation state", () => api.doctor()),
    api.desktopSettings().catch(() => null),
  ]);
  if (!doc) return;
  const d = doc.dictation ?? {};
  for (const [label, value] of dictationRows(d)) el.appendChild(displayRow(label, value));

  el.appendChild(heading("Engine"));
  let engine = d.engine ?? "none";
  const engineRow = controlRow("Transcribe with");
  engineRow.appendChild(
    segmented(
      [
        { value: "whisper_server", label: "Whisper server" },
        { value: "openai", label: "OpenAI" },
        { value: "none", label: "Off" },
      ],
      engine,
      (value) => {
        engine = value;
        urlRow.hidden = value === "none";
      },
    ),
  );
  el.appendChild(engineRow);
  const urlRow = controlRow("Endpoint URL");
  const url = document.createElement("input");
  url.type = "url";
  url.className = "settings-field";
  url.placeholder = "http://127.0.0.1:8178";
  url.value = d.url ?? "";
  url.setAttribute("aria-label", "Endpoint URL");
  urlRow.appendChild(url);
  urlRow.hidden = engine === "none";
  el.appendChild(urlRow);
  const setupOut = note();
  const actions = document.createElement("div");
  actions.className = "settings-actions";
  const save = button("Save engine", () =>
    busy(save, setupOut, async () => {
      const answer = await api.setupDictation({ engine, url: url.value.trim() || undefined });
      say(setupOut, `Dictation engine set to ${answer.engine}.`);
    }),
  );
  const download = button("Download whisper.cpp", () =>
    busy(download, setupOut, async () => {
      say(setupOut, "Downloading the whisper.cpp server and its model; this takes a few minutes.");
      const answer = await api.setupDictation({ engine: "whisper_server", url: url.value.trim() || undefined, download: true });
      say(setupOut, answer.installed ?? "Installed.");
    }),
  );
  actions.append(save, download);
  el.append(actions, setupOut);

  el.appendChild(heading("Push to talk"));
  const keyRow = displayRow("Shortcut", desk?.shortcut ?? "Ctrl+Shift+Space");
  const change = document.createElement("button");
  change.type = "button";
  change.className = "settings-link";
  change.textContent = "Change";
  change.addEventListener("click", () => ctx.go("Keyboard shortcuts"));
  const value = keyRow.querySelector(".row-value");
  const end = document.createElement("span");
  end.className = "settings-row-end";
  value.replaceWith(end);
  end.append(value, change);
  keyRow.appendChild(end);
  el.appendChild(keyRow);

  el.appendChild(heading("Test recording"));
  const testOut = note("Records three seconds on this machine's default microphone, then transcribes them.");
  const record = button("Record a 3 second test", () =>
    busy(record, testOut, async () => {
      say(testOut, "Recording for 3 seconds, speak now.");
      const heard = await api.dictationTest(3);
      say(testOut, `Heard "${heard.text}" in ${Number(heard.latency_secs).toFixed(2)} s.`);
    }),
  );
  const testActions = document.createElement("div");
  testActions.className = "settings-actions";
  testActions.appendChild(record);
  el.append(testActions, testOut);
}

// --- Keyboard shortcuts ---

export async function renderShortcuts(el) {
  let saved = await api.desktopSettings().catch(() => null);
  el.appendChild(heading("Push to talk"));
  const row = controlRow("Focus Omnix and its message field, from any app");
  const field = document.createElement("input");
  field.type = "text";
  field.readOnly = true;
  field.className = "settings-field settings-key";
  field.value = saved?.shortcut ?? "Ctrl+Shift+Space";
  field.setAttribute("aria-label", "Push to talk shortcut");
  const out = note();
  const change = button("Change", () => {
    field.value = "Press the new keys";
    field.focus();
  });
  change.disabled = !saved;
  field.addEventListener("keydown", async (e) => {
    if (field.value !== "Press the new keys") return;
    e.preventDefault();
    if (e.key === "Escape") {
      field.value = saved.shortcut;
      return;
    }
    const combo = shortcutFromEvent(e);
    if (!combo) return;
    try {
      saved = await api.setDesktopSettings({ shortcut: combo });
      field.value = saved.shortcut;
      say(out, `Push to talk is now ${saved.shortcut}.`);
    } catch (err) {
      field.value = saved.shortcut;
      say(out, reasonOf(err), true);
    }
  });
  field.addEventListener("blur", () => {
    if (saved && field.value === "Press the new keys") field.value = saved.shortcut;
  });
  row.append(field, change);
  el.append(row, out);
  if (!saved) say(out, "The desktop settings did not load, so the shortcut cannot change now.", true);

  el.appendChild(heading("In the app"));
  for (const [keys, what] of APP_SHORTCUTS) {
    const r = displayRow(what, keys);
    r.classList.add("settings-shortcut-row");
    el.appendChild(r);
  }
}

// --- Providers ---

// The doctor's last run folder sweep in one line, the
// terminal's words (`tui/sessions.rs`'s `retention_line`, both run
// `apps/omnix/src/tui/retention_line_cases.json`).
export function retentionLine(retention) {
  if (!retention || typeof retention !== "object") return "Last run folder sweep: none yet";
  const plural = (n, one, many) => `${n} ${n === 1 ? one : many}`;
  const bytes = Number(retention.bytes) || 0;
  // One decimal, floored (the terminal's rule): a tie such as 1280 bytes is
  // 1.2 KB in both, where toFixed would round it up.
  const tenths = (unit) => {
    const t = Math.floor((bytes * 10) / unit);
    return `${Math.floor(t / 10)}.${t % 10}`;
  };
  const size =
    bytes < 1024
      ? `${bytes} B`
      : bytes < 1048576
        ? `${tenths(1024)} KB`
        : bytes < 1073741824
          ? `${tenths(1048576)} MB`
          : `${tenths(1073741824)} GB`;
  const at = new Date(Number(retention.at) * 1000);
  const when = Number.isNaN(at.getTime()) ? "?" : `${at.toISOString().slice(0, 16).replace("T", " ")} UTC`;
  const kept = Array.isArray(retention.kept) ? retention.kept.length : 0;
  const folders = plural(Number(retention.deleted) || 0, "folder", "folders");
  return `Last run folder sweep: ${folders}, ${size} freed, ${plural(kept, "worktree", "worktrees")} kept, ${when}`;
}

// The server-wide rows above the provider cards: the
// idle compaction switch and the last folder sweep, both from `GET /doctor`.
function serverRows(el, doc) {
  const row = controlRow("Idle compaction");
  row.title = "Compact a session once after a turn ends past the context threshold, so the next turn never starts with the pause.";
  const out = note();
  const sw = document.createElement("input");
  sw.type = "checkbox";
  sw.className = "settings-switch";
  sw.checked = doc.compact?.idle !== false;
  sw.setAttribute("aria-label", "Idle compaction");
  sw.dataset.idleCompaction = "";
  sw.addEventListener("change", async () => {
    sw.setAttribute("aria-busy", "true");
    try {
      const saved = await api.setIdleCompaction(sw.checked);
      say(out, `Idle compaction: ${saved.idle ? "on" : "off"}`);
    } catch (err) {
      sw.checked = !sw.checked;
      say(out, reasonOf(err), true);
    } finally {
      sw.removeAttribute("aria-busy");
    }
  });
  row.appendChild(sw);
  const sweep = note(retentionLine(doc.retention));
  sweep.classList.add("settings-sweep");
  el.append(row, out, sweep);
}

export async function renderProviders(el) {
  const doc = await load(el, "The provider state", () => api.doctor());
  if (!doc) return;
  serverRows(el, doc);
  for (const row of doc.providers ?? []) {
    const title = document.createElement("span");
    title.className = "settings-card-name";
    const mark = markElement(row.id, null, 16);
    if (mark) title.appendChild(mark);
    title.appendChild(document.createTextNode(providerName(row.id)));
    const c = card(title, providerStatus(row));
    if (row.base_url) c.appendChild(displayRow("Endpoint", row.base_url));
    if (row.binary) c.appendChild(displayRow("Binary", row.binary));
    if (row.fix) {
      const fix = note(row.fix);
      fix.classList.add("is-fix");
      c.appendChild(fix);
    }
    const out = note();
    if (row.kind !== "plan") {
      const form = document.createElement("form");
      form.className = "settings-key-form";
      const key = document.createElement("input");
      key.type = "password";
      key.className = "settings-field";
      key.autocomplete = "off";
      key.spellcheck = false;
      key.placeholder = row.kind === "local" ? "API key, if the server wants one" : "API key";
      key.setAttribute("aria-label", `${providerName(row.id)} API key`);
      const store = document.createElement("button");
      store.type = "submit";
      store.className = "dialog-button";
      store.textContent = "Save key";
      form.addEventListener("submit", (e) => {
        e.preventDefault();
        const value = key.value.trim();
        if (!value) {
          say(out, "Paste a key first.", true);
          return;
        }
        busy(store, out, async () => {
          const answer = await api.storeKey(row.id, value);
          key.value = "";
          say(out, keyStoredText(answer));
        });
      });
      const probe = button("Probe", () =>
        busy(probe, out, async () => {
          say(out, "Sending one capped request...");
          const answer = await api.probeProvider(row.id);
          say(out, answer.reachable ? "Reachable: the endpoint answered." : "Not reachable: check the key and the endpoint.", !answer.reachable);
        }),
      );
      form.append(key, store, probe);
      c.appendChild(form);
    }
    if (row.id === "claude_code" || row.id === "codex") signInRows(c, row);
    c.appendChild(out);
    el.appendChild(c);
  }
}

// Sign in or Sign out for a subscription CLI. While the CLI
// waits on the browser, its URL as a link the system browser opens, a
// device code in a box with Copy, and Cancel; the final state after. A
// done sign in or a sign out tells the sidebar's account row to ask again.
const LOGIN_POLL_MS = 1000;
const LOGIN_DONE = ["done", "failed", "cancelled"];

function accountChanged() {
  window.dispatchEvent(new CustomEvent("omnix:account-changed"));
}

function signInRows(c, row) {
  const name = providerName(row.id);
  const box = document.createElement("div");
  box.className = "settings-login";
  const actions = document.createElement("div");
  actions.className = "settings-actions";
  const status = note();
  const waiting = document.createElement("div");
  waiting.className = "settings-login-waiting";
  waiting.hidden = true;
  let signedIn = row.logged_in === true;
  let current = null;

  const signIn = button("Sign in", () => begin());
  const signOut = button("Sign out", () =>
    busy(signOut, status, async () => {
      const answer = await api.logout(row.id);
      if (answer.ok) {
        signedIn = false;
        say(status, `Signed out of ${name}.`);
      } else {
        say(status, answer.message ?? "The sign out did not finish.", true);
      }
      accountChanged();
      draw();
    }),
  );
  const cancel = button("Cancel", () => {
    if (current) api.cancelLogin(current).catch((err) => say(status, reasonOf(err), true));
  });
  actions.append(signIn, signOut, cancel);

  // The last state the poll saw, so a redraw from elsewhere (a token saved
  // mid sign in) keeps Cancel and the waiting box as they are.
  let shownState = null;
  function draw(state = shownState) {
    shownState = state;
    const running = state === "starting" || state === "waiting";
    signIn.hidden = running || signedIn;
    signOut.hidden = running || !signedIn;
    cancel.hidden = !running;
    waiting.hidden = state !== "waiting";
  }

  function showWaiting(view) {
    waiting.replaceChildren();
    if (!view.url) {
      // The CLI runs and printed no link: it may have opened the browser
      // itself. The link is asked for only on request, since the run that
      // shows it ends this one (`POST /login/{id}/terminal`).
      // Once the link is being asked for (the server's message changes),
      // the ask is not offered again.
      if (!(view.message ?? "").startsWith("the browser should have opened")) {
        waiting.appendChild(note("Asking the CLI for the link..."));
        return;
      }
      waiting.appendChild(note(`The browser should have opened to sign in to ${name}.`));
      // Sent once: the button stays off after the ask, on again only if
      // it failed.
      const show = button("Show me the link", async () => {
        show.disabled = true;
        try {
          await api.loginTerminal(current);
          say(status, "Asking the CLI for the link...");
        } catch (err) {
          show.disabled = false;
          say(status, reasonOf(err), true);
        }
      });
      const row = document.createElement("div");
      row.className = "settings-actions";
      row.appendChild(show);
      waiting.appendChild(row);
      return;
    }
    const link = document.createElement("button");
    link.type = "button";
    link.className = "settings-link settings-login-url";
    link.textContent = view.url;
    link.title = "Open in the browser";
    link.addEventListener("click", () => openExternalLink(view.url));
    waiting.appendChild(note(`Finish signing in to ${name} in the browser:`));
    waiting.appendChild(link);
    if (view.code) {
      const form = document.createElement("div");
      form.className = "settings-key-form";
      const code = document.createElement("input");
      code.className = "settings-field settings-key";
      code.readOnly = true;
      code.value = view.code;
      code.setAttribute("aria-label", "One-time code");
      const copy = button("Copy", async () => {
        try {
          await navigator.clipboard.writeText(view.code);
          copy.textContent = "Copied";
        } catch {
          code.select();
        }
      });
      form.append(code, copy);
      waiting.appendChild(note("Enter this one-time code on that page:"));
      waiting.appendChild(form);
    }
    // Claude may show a code in the browser and ask for it back; only a
    // real sign in shows which it does, so the field is always offered.
    if (row.id === "claude_code") waiting.appendChild(pasteCodeForm());
  }

  function pasteCodeForm() {
    const form = document.createElement("form");
    form.className = "settings-key-form";
    const field = document.createElement("input");
    field.className = "settings-field";
    field.autocomplete = "off";
    field.spellcheck = false;
    field.placeholder = "Paste the code, if the browser shows one";
    field.setAttribute("aria-label", "Sign in code");
    const send = document.createElement("button");
    send.type = "submit";
    send.className = "dialog-button";
    send.textContent = "Send code";
    form.addEventListener("submit", (e) => {
      e.preventDefault();
      const value = field.value.trim();
      if (!value || !current) {
        say(status, "Paste the code the browser showed.", true);
        return;
      }
      busy(send, status, async () => {
        await api.sendLoginCode(current, value);
        field.value = "";
        say(status, "Code sent. Waiting for the CLI...");
      });
    });
    form.append(field, send);
    return form;
  }

  async function begin() {
    say(status, "");
    let started;
    try {
      started = await api.startLogin(row.id);
    } catch (err) {
      // 409: one is already running for this provider; follow that one.
      if (err.status === 409) {
        try {
          started = { id: JSON.parse(err.message.slice(err.message.indexOf("{")))?.id };
        } catch {
          started = null;
        }
      }
      if (!started?.id) {
        say(status, reasonOf(err), true);
        return;
      }
    }
    current = started.id;
    say(status, `Starting the ${name} sign in...`);
    draw("starting");
    let shown = null;
    while (box.isConnected && current === started.id) {
      let view;
      try {
        view = await api.loginState(started.id);
      } catch (err) {
        say(status, reasonOf(err), true);
        break;
      }
      if (view.state === "waiting" && JSON.stringify(view) !== shown) {
        shown = JSON.stringify(view);
        showWaiting(view);
        say(status, "Waiting for the browser...");
      }
      draw(view.state);
      if (LOGIN_DONE.includes(view.state)) {
        current = null;
        if (view.state === "done") {
          signedIn = true;
          say(status, `Signed in to ${name}.`);
          accountChanged();
        } else if (view.state === "failed") {
          say(status, `The sign in failed: ${view.message ?? "no reason given"}`, true);
        } else {
          say(status, "The sign in was cancelled.");
        }
        draw();
        return;
      }
      await new Promise((r) => setTimeout(r, LOGIN_POLL_MS));
    }
  }

  box.append(actions, waiting, status);
  // After a token is saved the card reads the CLI again: its status line
  // and its Sign in or Sign out.
  async function refreshCard() {
    try {
      const doc = await api.doctor();
      const fresh = (doc?.providers ?? []).find((p) => p.id === row.id);
      if (!fresh) return true;
      signedIn = fresh.logged_in === true;
      const sub = c.querySelector(".settings-card-sub");
      if (sub) sub.textContent = providerStatus(fresh);
      draw();
      return true;
    } catch (err) {
      say(status, `Token saved, but the card did not refresh: ${reasonOf(err)}`, true);
      return false;
    }
  }

  if (row.id === "claude_code") box.appendChild(tokenForm(status, refreshCard));
  draw();
  c.appendChild(box);
}

// The non-browser route for claude: a `claude setup-token` token, stored as
// `CLAUDE_CODE_OAUTH_TOKEN` in the server's config. It covers model
// requests only, and applies to the next turn.
function tokenForm(status, onSaved) {
  const form = document.createElement("form");
  form.className = "settings-key-form";
  const token = document.createElement("input");
  token.type = "password";
  token.className = "settings-field";
  token.autocomplete = "off";
  token.spellcheck = false;
  token.placeholder = "Or paste a token from claude setup-token";
  token.setAttribute("aria-label", "Claude Code OAuth token");
  const save = document.createElement("button");
  save.type = "submit";
  save.className = "dialog-button";
  save.textContent = "Save token";
  form.addEventListener("submit", (e) => {
    e.preventDefault();
    const value = token.value.trim();
    if (!value) {
      say(status, "Paste a token first.", true);
      return;
    }
    busy(save, status, async () => {
      await api.storeClaudeToken(value);
      token.value = "";
      accountChanged();
      if (await onSaved()) {
        say(status, "Token saved. It covers model requests only and applies to the next turn.");
      }
    });
  });
  form.append(token, save);
  return form;
}

// --- Permissions ---

export async function renderPermissions(el, ctx) {
  const row = ctx.sessionRow;
  if (row) {
    el.appendChild(heading("This session"));
    el.appendChild(displayRow("Permission mode", row.mode ?? "default"));
    el.appendChild(note("A turn can run under another mode: pick it from the composer's permission chip."));
    const chip = sandboxChip(row.sandbox);
    if (chip) {
      el.appendChild(displayRow("Sandbox", chip.text));
      if (row.sandbox.reason) el.appendChild(note(row.sandbox.reason));
      const out = note();
      const sw = controlRow("Run its commands");
      sw.appendChild(
        segmented(
          SANDBOX_MODES.map((m) => ({ value: m, label: m })),
          row.sandbox.mode,
          (mode) => {
            const run = async () => {
              try {
                const answer = await api.setSandbox(row.id, mode);
                say(out, `Sandbox: ${sandboxChip(answer.sandbox)?.text ?? mode}`);
              } catch (err) {
                say(out, reasonOf(err), true);
              }
            };
            if (mode === "unconfined") confirmUnconfined(run);
            else run();
          },
        ),
      );
      el.append(sw, out);
    }
  } else {
    el.appendChild(note("Open a session to see its mode, its sandbox and the settings of its folder."));
  }
  if (row?.cwd) {
    const s = await load(el, "The settings", () => api.settingsLevels(row.cwd));
    if (s) {
      el.appendChild(heading("Resolved settings"));
      el.appendChild(displayRow("Default mode for this folder", s.mode));
      for (const line of s.errors ?? []) el.appendChild(note(line, true));
      for (const level of s.levels ?? []) {
        const c = card(scopeName(level.scope), level.exists ? level.path : `${level.path}, not present`);
        if (level.error) c.appendChild(note(`Refused: ${level.error}`, true));
        if (level.exists && !level.error) {
          for (const [label, value] of permissionRows(level)) c.appendChild(displayRow(label, value));
        }
        el.appendChild(c);
      }
    }
  }
  await renderTrustStore(el);
}

async function renderTrustStore(el) {
  el.appendChild(heading("Trusted project hooks"));
  const store = await load(el, "The trust store", () => api.trustStore());
  if (!store) return;
  // A root may hold only its MCP servers' trust (`mcp_hash`),
  // which Settings > MCP servers answers.
  const entries = Object.entries(store.projects ?? {}).filter(([, entry]) => entry?.hooks_hash);
  if (!entries.length) {
    el.appendChild(note("No project's hooks are trusted yet."));
    return;
  }
  for (const [root, entry] of entries) {
    const r = displayRow(root, `since ${trustedAt(entry.at)}`);
    const out = note();
    const revoke = button("Revoke", () =>
      busy(revoke, out, async () => {
        await api.setTrust(root, entry.hooks_hash, false);
        r.remove();
        say(out, `Revoked: ${root}'s hooks ask again on its next turn.`);
      }),
    );
    r.appendChild(revoke);
    el.append(r, out);
  }
}

// --- Hooks ---

export async function renderHooks(el, ctx) {
  const cwd = ctx.sessionRow?.cwd;
  if (!cwd) {
    el.appendChild(note("Open a session to see the hooks that run in its folder."));
    return;
  }
  const s = await load(el, "The hooks", () => api.settingsLevels(cwd));
  if (!s) return;
  el.appendChild(
    displayRow("Disable all hooks", s.disable_all_hooks ? "on, from managed or user settings" : "off"),
  );
  el.appendChild(
    displayRow("Managed hooks only", s.allow_managed_hooks_only ? "on, from managed settings" : "off"),
  );
  for (const line of s.notices ?? []) el.appendChild(note(line));

  const project = s.project ?? {};
  if (project.hooks_hash) {
    const out = note();
    const row = controlRow(`Trust the project hooks in ${project.root}`);
    const sw = document.createElement("input");
    sw.type = "checkbox";
    sw.className = "settings-switch";
    sw.checked = !!project.trusted;
    sw.setAttribute("aria-label", "Trust the project hooks");
    sw.addEventListener("change", async () => {
      sw.setAttribute("aria-busy", "true");
      try {
        await api.setTrust(project.root, project.hooks_hash, sw.checked);
        say(out, sw.checked ? "Trusted: they run from the next turn." : "Untrusted: the next turn asks again.");
      } catch (err) {
        sw.checked = !sw.checked;
        say(out, reasonOf(err), true);
      } finally {
        sw.removeAttribute("aria-busy");
      }
    });
    row.appendChild(sw);
    el.append(row, out);
  }

  for (const level of s.levels ?? []) {
    if (!level.hooks?.length) continue;
    const c = card(scopeName(level.scope), hookState(level, s));
    for (const hook of level.hooks) {
      const [when, what] = hookRow(hook);
      c.appendChild(displayRow(when, what));
    }
    el.appendChild(c);
  }
  if (!(s.levels ?? []).some((l) => l.hooks?.length)) el.appendChild(note("No settings file declares a hook."));
}

// --- Usage ---

export function renderUsage(el, ctx) {
  const { rows, total } = usageTable(ctx.sessions);
  el.appendChild(displayRow("Sessions", String(rows.length)));
  el.appendChild(displayRow("Total cost", costText(total)));
  if (!rows.length) return;
  const table = document.createElement("table");
  table.className = "settings-table";
  const head = table.createTHead().insertRow();
  for (const label of ["Session", "Model", "Tokens", "Cost"]) {
    const th = document.createElement("th");
    th.textContent = label;
    head.appendChild(th);
  }
  const body = table.createTBody();
  for (const r of rows) {
    const tr = body.insertRow();
    for (const value of [r.title, r.model, r.tokens.toLocaleString("en-US"), costText(r.cost)]) {
      tr.insertCell().textContent = value;
    }
  }
  el.appendChild(table);
}

// --- About ---

// The page opens with the rail mark and the name, the version and the
// commit `GET /health` gave under it.
export function aboutHead(health) {
  const head = document.createElement("div");
  head.className = "about-head";
  const name = document.createElement("div");
  name.className = "about-name";
  name.textContent = "Omnix";
  const version = document.createElement("div");
  version.className = "about-line";
  version.textContent = health?.version ? `Version ${health.version}` : "Version: the server has not answered yet";
  head.append(railMark(32), name, version);
  if (health?.commit) {
    const commit = document.createElement("div");
    commit.className = "about-line";
    commit.textContent = `Commit ${health.commit}`;
    head.appendChild(commit);
  }
  return head;
}

export async function renderAbout(el, ctx) {
  el.appendChild(aboutHead(ctx.health));
  if (api.isTauriApp) {
    const out = note();
    const row = controlRow("Updates");
    const check = button("Check for updates", () =>
      busy(check, out, async () => {
        const found = await api.checkUpdate();
        say(out, found.version ? `Omnix ${found.version} is available.` : "This is the newest version.");
      }),
    );
    row.appendChild(check);
    el.append(row, out);
  }
  el.appendChild(heading("Documentation"));
  const doc = await load(el, "The documentation", () => api.docs());
  if (!doc) return;
  const body = document.createElement("div");
  // The transcript's own reply styles (transcript.css), so the doc reads
  // in the type a reply does.
  body.className = "line paragraph settings-docs";
  for (const block of parseMarkdownBlocks(unwrapMarkdown(doc.markdown ?? ""))) {
    body.appendChild(renderMarkdownBlock(block));
  }
  el.appendChild(body);
}

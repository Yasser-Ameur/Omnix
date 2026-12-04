// The desktop's plugin host (docs/omnix.md 4.17): reads `GET /plugins`,
// fetches each enabled plugin's embedded bundle, and runs it only inside frames of its own,
// `<iframe sandbox="allow-scripts">` documents with an opaque origin and a
// CSP that opens no connection: a hidden main frame per start for its
// actions and slash commands, and one frame per slot it draws (its sidebar
// section's body, its sidebar tab's body, its pane's body, its Settings
// panel, each transcript item of a kind it renders). Each frame runs plugin-frame.js's runtime,
// which imports the bundle there; this page never runs plugin code. The
// one way between them is postMessage: the host takes a message only from
// a frame it made, answers `request`, `asset` and `decide` under the
// plugin's own `/plugins/<id>/` alone, relays `send` between that plugin's
// own frames, and posts the items a frame subscribed to.
//
// The spec a bundle registers in each frame, every slot optional:
//   {id, sidebar: {title, render(el, api)}, tab: {title, render(el, api)},
//    pane: {title, render(el, api)},
//    headerActions: [{label, icon?, run(api)}], composerActions: [...],
//    slashCommands: [{name, description, run(args, api)}],
//    renderers: {kind: render(data, el, api)}, settings(el, api),
//    activate(api)}
// and the api it gets back, the frame's own:
//   {id, slot, request(method, path, body), asset(file),
//    decide(session, turn, tool_call_id, allow, note?),
//    on(kind, handler(data, {session, kind})) -> unsubscribe,
//    send(data), onMessage(handler(data, {slot})) -> unsubscribe,
//    onVisible(handler(visible)) -> unsubscribe,
//    setTimeout(fn, ms) -> cancel, setInterval(fn, ms) -> cancel}

import * as api from "./api.js";
import { flash } from "./notice.js";
import { failed, maskIcon, slotNode, tabTitle } from "./plugin-slots.js";
import { frameRuntime } from "./plugin-frame.js";

// id -> {row, fetched, failed, active, gen, error, flashed, styleText,
//        scriptText, descriptor, main, nodes, icons}
const entries = new Map();
const kindOwner = new Map(); // log kind -> plugin id
const mounts = new Map(); // slot -> {el, panel?, onRedraw?} the core mounted
// The plugin whose sidebar tab is shown (`setPluginTab`), null for Sessions.
let shownTab = null;
// Every frame made and not yet dropped: {entry, gen, slot, frame, secret,
// born, loads, wrap, kinds, seen, invokes, ready, done, lost?, run?}.
const frames = new Set();

// The one inline script of every frame, and its hash, which the frame's own
// CSP and the page's (tauri.conf.json) both name; dev/plugin_slots_test.mjs
// checks all three agree, so a change to plugin-frame.js updates the hash
// here and in tauri.conf.json. Line ends are folded, so a checkout with
// CRLF serves the same script.
export const FRAME_RUNTIME_SCRIPT = `(${frameRuntime.toString().replace(/\r\n/g, "\n")})(window);`;
export const FRAME_RUNTIME_HASH = "sha256-kNalBYF1WF7a6r9WrdtSG0IcaywQfAs39uDITUhXxEY=";

// The sandbox and the policy every plugin frame runs under: scripts and
// nothing else, an opaque origin, no connection, no form, no navigation,
// no inline script but the runtime.
export const FRAME_SANDBOX = "allow-scripts";
export const FRAME_CSP = `default-src 'none'; script-src '${FRAME_RUNTIME_HASH}' blob:; style-src 'unsafe-inline'; `
  + "img-src data: blob:; font-src data:; media-src data: blob:; frame-src 'none'; child-src 'none'";

// The methods a frame's `request` may use.
const METHODS = ["GET", "POST", "PUT", "PATCH", "DELETE"];
// The tallest a settings panel or an item run may ask to be, in CSS
// pixels; a pane is held to the right column, a section to the window.
const MAX_HEIGHT = 100000;
// How fresh the person's gesture must be for `columns.toggle`, and how
// often one plugin may toggle, in milliseconds.
const GESTURE_MS = 1000;
// The longest draft `composer.set` takes, in characters.
const MAX_DRAFT = 20000;
// How many items an item run draws before its "Show more", and how many
// item run frames one plugin keeps live across the whole transcript: past
// that its oldest run folds behind a "Show" button and its frame goes, so
// a renderer that fails every other item still costs at most `frames`.
export const RUN_CAP = { items: 50, frames: 10 };
// How long a frame out of the page is kept, in case its caller is still
// putting it in (a settings card is built before it is shown).
export const frameBounds = { unseenMs: 10000 };

// The core's own hook points for the calls a frame may make of the page,
// each set once by app.js (`setPluginHooks`): open a session as its row's
// click does, the session on screen as `{id, cwd}`, and a plugin draft in
// the composer.
const hooks = {
  openSession: async () => {
    throw new Error("the app cannot open a session yet");
  },
  activeSession: () => null,
  composerSet: () => {
    throw new Error("the app has no composer yet");
  },
  toggleColumn: () => {
    throw new Error("the app has no right column yet");
  },
};
export function setPluginHooks(given) {
  Object.assign(hooks, given);
}

window.addEventListener?.("message", onMessage);

// How long boot or a Settings card waits on one plugin frame: its script,
// its register, its activate and its draw.
export const pluginWait = { ms: 5000 };

// `work`, or a rejection naming `what` once `pluginWait.ms` passed. A
// `work` that fails after the bound is dropped, never left unhandled.
function within(work, what) {
  let timer;
  work.catch(() => {});
  const late = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`${what} did not finish within ${pluginWait.ms / 1000} s`)), pluginWait.ms);
  });
  return Promise.race([work, late]).finally(() => clearTimeout(timer));
}

// Reads the plugin list, starts every enabled plugin not started yet whose
// bundle arrived, and stops the others to match their rows; safe to call
// again (boot retries, a toggle in Settings). Answers `{rows, error}`:
// `error` is the server's reason when the list could not be read, so a
// caller never mistakes it for an empty build. Calls run one after
// another, so two that overlap never start one plugin twice.
let queue = Promise.resolve();
export function loadPlugins() {
  const run = queue.then(loadOnce);
  queue = run.catch(() => {});
  return run;
}

async function loadOnce() {
  let rows;
  try {
    rows = (await api.pluginRequest("GET", "/plugins")) ?? [];
  } catch (err) {
    return { rows: [], error: reasonOf(err) };
  }
  const fetches = [];
  for (const row of rows) {
    const entry = entries.get(row.id) ?? newEntry();
    entry.row = row;
    entries.set(row.id, entry);
    for (const kind of row.log_kinds ?? []) kindOwner.set(kind, row.id);
    if (!row.enabled) {
      if (entry.active) stop(entry);
    } else if (row.ui && !entry.fetched && !entry.active) {
      entry.error = null;
      fetches.push(within(fetchBundle(entry), "its interface").then(
        () => (entry.fetched = true),
        (err) => (entry.error = reasonOf(err)),
      ));
    }
  }
  // A bundle whose files did not arrive ran no code, so the next load
  // fetches it again.
  await Promise.all(fetches);
  const starts = rows
    .map((row) => entries.get(row.id))
    .filter((entry) => entry.row.enabled && entry.fetched && !entry.active && !entry.failed);
  await Promise.all(starts.map(tryStart));
  // Items drawn before any list named their plugin draw again now, with
  // its renderer or its name.
  for (const el of [...itemEls]) {
    const item = drawn.get(el);
    const kind = el.dataset.pluginKind;
    if (!item?.early || !kindOwner.has(kind)) continue;
    item.early = false;
    runs.delete(el);
    el.className = item.hostClass;
    el.replaceChildren();
    pluginRenderer(kind)(item.data, el);
  }
  // Said once in the main window too, for a user who never opens Settings;
  // with Settings open, the card already says it.
  const settingsOpen = document.querySelector(".settings-page")?.hidden === false;
  for (const row of rows) {
    const entry = entries.get(row.id);
    if (entry.error == null || entry.flashed) continue;
    entry.flashed = true;
    if (!settingsOpen) say(`${nameOf(entry)} failed to load: ${entry.error}`);
  }
  redrawSlots();
  return { rows, error: null };
}

function newEntry() {
  return { fetched: false, failed: false, active: false, gen: 0, error: null, nodes: new Map(), icons: new Map() };
}

function nameOf(entry) {
  return entry.row.name ?? entry.row.id;
}

async function fetchBundle(entry) {
  const { id } = entry.row;
  const manifest = entry.row.ui;
  if (manifest.id !== id) throw new Error(`its manifest names ${manifest.id}, not ${id}`);
  const [style, script] = await Promise.all([
    typeof manifest.style === "string" ? api.pluginAsset(id, manifest.style) : null,
    typeof manifest.script === "string" ? api.pluginAsset(id, manifest.script) : null,
  ]);
  entry.styleText = style ? style.text ?? "" : null;
  entry.scriptText = script ? script.text ?? "" : null;
}

// `start`, and on a failure the plugin is stopped with the reason on its
// card; only an enable from its card starts it again.
async function tryStart(entry) {
  try {
    await start(entry);
    redrawItems(entry);
  } catch (err) {
    stop(entry);
    entry.error = reasonOf(err);
    entry.failed = true;
  }
}

// At load and on every enable: a fresh main frame, whose descriptor says
// what the slots draw. Slots are drawn by the caller's redraw.
async function start(entry) {
  if (entry.active) return;
  entry.error = null;
  entry.gen += 1;
  entry.active = true;
  entry.descriptor = describe(null);
  if (entry.scriptText == null) return;
  const rec = makeFrame(entry, "main");
  rec.frame.hidden = true;
  document.body.appendChild(rec.frame);
  entry.main = rec;
  const { descriptor, error } = await within(rec.done, "its script");
  if (error) throw new Error(error);
  entry.descriptor = describe(descriptor);
  rec.lost = (reason) => {
    stop(entry);
    entry.error = reason;
    entry.failed = true;
    say(`${nameOf(entry)} was stopped: ${reason}`);
    redrawSlots();
  };
}

// On a disable or a failed start: every frame of the plugin goes, which
// ends everything its code started there, and its items draw again.
function stop(entry) {
  entry.active = false;
  for (const rec of [...frames]) if (rec.entry === entry) dropFrame(rec);
  entry.main = null;
  entry.descriptor = null;
  for (const node of entry.nodes.values()) node?.remove();
  entry.nodes.clear();
  redrawItems(entry);
}

// The main frame's descriptor, checked again here: it is data a plugin
// wrote, so every field is coerced and anything else is dropped.
function describe(given) {
  const d = given && typeof given === "object" ? given : {};
  const text = (v) => (typeof v === "string" ? v : null);
  const box = (v) => (v && typeof v === "object" ? { title: text(v.title), error: text(v.error) } : null);
  const tab = box(d.tab);
  if (tab) tab.title = tabTitle(tab.title);
  const index = (v) => Number.isInteger(v?.index) && v.index >= 0;
  const actions = (v) =>
    Array.isArray(v) ? v.filter(index).map((a) => ({ index: a.index, label: text(a.label), icon: text(a.icon) })) : [];
  return {
    sidebar: box(d.sidebar),
    tab,
    pane: box(d.pane),
    chatEmpty: box(d.chatEmpty),
    chatEnd: box(d.chatEnd),
    headerActions: actions(d.headerActions),
    composerActions: actions(d.composerActions),
    slashCommands: Array.isArray(d.slashCommands)
      ? d.slashCommands
        .filter((c) => index(c) && typeof c.name === "string" && /^[a-z-]+$/.test(c.name))
        .map((c) => ({ index: c.index, name: c.name, description: text(c.description) ?? "" }))
      : [],
    renderers: Array.isArray(d.renderers) ? d.renderers.filter((k) => typeof k === "string") : [],
    settings: d.settings === true,
  };
}

// ---- Frames --------------------------------------------------------------

// The srcdoc of every plugin frame: its CSP first, then its secret, which
// the runtime takes and removes before the bundle loads, then the runtime.
function frameDocument(secret) {
  return "<!doctype html><html><head><meta charset=\"utf-8\">"
    + `<meta http-equiv="Content-Security-Policy" content="${FRAME_CSP}">`
    + `<meta name="omnix-frame" content="${secret}">`
    + `<script type="module">${FRAME_RUNTIME_SCRIPT}</` + "script></head><body></body></html>";
}

// 128 random bits, as hex.
function mintSecret() {
  return [...crypto.getRandomValues(new Uint8Array(16))].map((b) => b.toString(16).padStart(2, "0")).join("");
}

// A frame for `slot` of `entry`, not yet in the page: the caller puts it
// where it draws. `done` settles with the frame's `ready`, or with an
// error once it is dropped.
function makeFrame(entry, slot, extra = {}) {
  const frame = document.createElement("iframe");
  frame.setAttribute("sandbox", FRAME_SANDBOX);
  frame.className = `plugin-frame plugin-frame-${slot}`;
  frame.setAttribute("title", `${nameOf(entry)}: ${slot}`);
  frame.dataset.plugin = entry.row.id;
  const rec = {
    entry, gen: entry.gen, slot, frame, secret: mintSecret(), born: Date.now(), loads: 0,
    wrap: [], kinds: new Set(), seen: false, invokes: new Map(), ...extra,
  };
  rec.done = new Promise((resolve) => (rec.ready = resolve));
  pruneFrames();
  frames.add(rec);
  watchTheme();
  // The srcdoc's own load is the one a frame gets: a second means it
  // navigated (or was moved, which no slot does), and its page is no
  // longer the one the host wrote.
  frame.addEventListener("load", () => {
    rec.loads += 1;
    if (rec.loads > 1) evict(rec, "it left its page");
  });
  frame.srcdoc = frameDocument(rec.secret);
  return rec;
}

function dropFrame(rec, reason = "it was stopped") {
  frames.delete(rec);
  rec.ready({ error: reason });
  for (const answer of rec.invokes.values()) answer(reason);
  rec.invokes.clear();
  rec.frame.remove();
}

// A frame that broke the bridge's rules (a message without its secret, a
// second hello, a second load) leaves the page at once, and whatever it
// drew says why: a slot its failed row, a run its generic items, a main
// frame its plugin's card.
function evict(rec, reason) {
  if (!frames.has(rec)) return;
  console.error(`plugin ${rec.entry.row.id}: its ${rec.slot} frame was dropped: ${reason}`);
  dropFrame(rec, reason);
  rec.lost?.(reason);
}

// Frames a slot's element took out of the page before they said hello
// never will; they go once they are old enough that no caller is still
// putting them in.
function pruneFrames() {
  const now = Date.now();
  for (const rec of [...frames]) {
    if (rec.slot !== "main" && rec.frame.isConnected === false && now - rec.born > frameBounds.unseenMs) dropFrame(rec);
  }
}

// How many frames the host holds a record for, for its tests.
export function heldFrames() {
  return frames.size;
}

// A frame drawing `slot` into `container`: answers its failure's words,
// or null once it drew. A failed frame is dropped; one evicted after it
// drew calls `onLost` with the reason.
async function drawFrame(entry, slot, container, extra, noun, onLost) {
  const rec = makeFrame(entry, slot, extra);
  container.appendChild(rec.frame);
  const error = await within(rec.done, `its ${noun}`).then(({ error: e }) => e ?? null, reasonOf);
  if (error && frames.has(rec)) dropFrame(rec);
  if (!error && onLost) rec.lost = onLost;
  return error;
}

function live(rec) {
  return frames.has(rec) && rec.entry.active && rec.gen === rec.entry.gen;
}

function post(rec, msg) {
  try {
    rec.frame.contentWindow?.postMessage(msg, "*");
  } catch (err) {
    console.error(`plugin ${rec.entry.row.id}: a message to its ${rec.slot} frame failed`, err);
  }
}

// The bridge's host side: a message counts only from a frame this host
// made, as its own opaque origin.
function onMessage(e) {
  if (!e?.source) return;
  let rec = null;
  for (const r of frames) {
    if (r.frame.contentWindow === e.source) {
      rec = r;
      break;
    }
  }
  if (!rec || e.origin !== "null") return;
  const msg = e.data;
  if (!msg || typeof msg !== "object" || msg.secret !== rec.secret) {
    evict(rec, "it sent a message without its secret");
    return;
  }
  if (typeof msg.type !== "string") return;
  switch (msg.type) {
    case "hello":
      if (rec.seen) {
        evict(rec, "it said hello twice");
        break;
      }
      rec.seen = true;
      sendInit(rec);
      break;
    case "drawn":
      if (rec.run && Number.isInteger(msg.index)) runDrawn(rec.run, msg.index, typeof msg.error === "string" ? msg.error : null);
      break;
    case "ready":
      rec.ready({ descriptor: msg.descriptor, error: typeof msg.error === "string" ? msg.error : null });
      break;
    case "call":
      answerCall(rec, msg);
      break;
    case "subscribe":
      rec.kinds = new Set(Array.isArray(msg.kinds) ? msg.kinds.filter((k) => typeof k === "string") : []);
      break;
    case "send":
      if (!live(rec)) break;
      for (const other of frames) {
        if (other !== rec && other.entry === rec.entry && live(other) && other.seen) {
          post(other, { type: "message", data: msg.data, slot: rec.slot });
        }
      }
      break;
    case "size":
      if (!["main", "pane", "tab"].includes(rec.slot) && Number.isFinite(msg.height)) {
        rec.frame.style.height = `${Math.min(tallest(rec), Math.max(0, Math.ceil(msg.height)))}px`;
      }
      break;
    case "done":
      rec.invokes.get(msg.id)?.(typeof msg.error === "string" ? msg.error : null);
      rec.invokes.delete(msg.id);
      break;
    default:
      break;
  }
}

// The most a frame may ask for: a section or a chat slot no more than the
// window, a panel or a run the fixed cap. A pane and a tab ask for
// nothing: each fills its share of the column or the sidebar.
function tallest(rec) {
  if (["sidebar", "chat-empty", "chat-end"].includes(rec.slot)) return globalThis.innerHeight || MAX_HEIGHT;
  return MAX_HEIGHT;
}

async function sendInit(rec) {
  const { entry } = rec;
  const css = await pageCss();
  if (!frames.has(rec)) return;
  post(rec, {
    type: "init",
    id: entry.row.id,
    slot: rec.slot,
    items: rec.run ? rec.run.items.slice(0, (rec.run.sent = Math.min(rec.run.items.length, rec.run.cap))) : undefined,
    script: entry.scriptText,
    style: entry.styleText ?? "",
    css,
    theme: pageTheme(),
    viewport: globalThis.innerHeight,
    wrap: rec.wrap,
    visible: tabShown(rec),
    phone: phone(),
  });
}

// One `call` from a frame, answered with a `result` whatever happens.
async function answerCall(rec, msg) {
  const { id, method, args } = msg;
  let reply;
  try {
    reply = { type: "result", id, ok: true, value: await bridged(rec, method, Array.isArray(args) ? args : [], msg) };
  } catch (err) {
    reply = {
      type: "result",
      id,
      ok: false,
      error: { message: err?.message ?? String(err), status: err?.status, reason: err?.reason ?? null },
    };
  }
  if (frames.has(rec)) post(rec, reply);
}

// What a frame may ask of the host, and nothing else: its own routes, its
// own bundle files, and a decision through its own decide route.
async function bridged(rec, method, args, msg = {}) {
  const { entry } = rec;
  const { id } = entry.row;
  if (!live(rec)) throw new Error(`${nameOf(entry)} is turned off`);
  if (method === "request") {
    const [verb, path, body] = args;
    const upper = String(verb).toUpperCase();
    if (!METHODS.includes(upper)) throw new Error(`a plugin request is GET, POST, PUT, PATCH or DELETE, not ${verb}`);
    return api.pluginRequest(upper, `/plugins/${id}/${ownPath(path)}`, body ?? undefined);
  }
  if (method === "decide") {
    const [session, turn, toolCallId, allow, note] = args;
    return api.pluginRequest("POST", `/plugins/${id}/decide`, {
      session,
      turn: turn ?? undefined,
      tool_call_id: toolCallId,
      allow: allow === true,
      note: note ?? undefined,
    });
  }
  if (method === "asset") return api.pluginAssetData(id, ownPath(args[0]));
  if (method === "openSession") {
    const [session] = args;
    if (typeof session !== "string" || !/^[A-Za-z0-9_-]{1,128}$/.test(session)) throw new Error("a session id is a plain string");
    // The server's own rule, the one its decide route keeps: a 403 rejects
    // here with its sentence and opens nothing.
    await api.pluginRequest("GET", `/plugins/${id}/owns/${session}`);
    await hooks.openSession(session);
    // On a phone the sidebar is an overlay a tap on a session row closes
    // (pair.js); a tap in a frame never reaches the page, so the open does.
    if (phone()) document.getElementById?.("shell")?.classList.add("sidebar-collapsed");
    return null;
  }
  if (method === "activeSession") {
    const active = hooks.activeSession();
    return active ? { id: String(active.id), cwd: active.cwd == null ? null : String(active.cwd) } : null;
  }
  if (method === "columnsToggle") {
    if (args[0] !== "right") throw new Error("columns.toggle takes \"right\" alone");
    // The person's own: a trusted gesture in the frame within the bound, or
    // the main frame running an action or command the person just invoked;
    // and once a second at most, so no bundle can flicker the column.
    const now = Date.now();
    const age = msg.gestureAge;
    const gestured = (typeof age === "number" && age >= 0 && age <= GESTURE_MS)
      || (rec.slot === "main" && now - (rec.invokedAt ?? -Infinity) <= GESTURE_MS);
    if (!gestured) throw new Error("columns.toggle needs a click in the plugin");
    if (now - (entry.lastToggle ?? -Infinity) < GESTURE_MS) throw new Error("columns.toggle runs once a second");
    entry.lastToggle = now;
    hooks.toggleColumn("right");
    return null;
  }
  if (method === "composerSet") {
    const [text] = args;
    if (typeof text !== "string") throw new Error("a composer draft is a string");
    if (text.length > MAX_DRAFT) throw new Error(`a composer draft is at most ${MAX_DRAFT} characters`);
    hooks.composerSet(text, nameOf(entry));
    return null;
  }
  throw new Error(`a plugin frame cannot call ${method}`);
}

// A path under the plugin's own routes, or a thrown refusal: the URL
// parser folds `.` and `..` segments (`%2e` too), so `../other/settings`
// would reach another plugin's routes, and it drops a tab or newline.
export function ownPath(path) {
  if (typeof path !== "string") throw new Error("a plugin path is a string");
  const rest = path.replace(/^\/+/, "");
  // eslint-disable-next-line no-control-regex
  if (/[\u0000-\u001f\u007f\\#]/.test(rest)) throw new Error(`a plugin path holds no backslash, # or control character: ${JSON.stringify(path)}`);
  const query = rest.indexOf("?");
  for (const segment of (query < 0 ? rest : rest.slice(0, query)).split("/")) {
    let word;
    try {
      word = decodeURIComponent(segment);
    } catch {
      throw new Error(`a plugin path is percent-encoded right: ${path}`);
    }
    if (word === "." || word === "..") throw new Error(`a plugin path stays under its own routes: ${path}`);
  }
  return rest;
}

// The page's own stylesheets as text, every font inlined as a data: URL,
// so a frame's opaque origin needs no request to draw in the app's type.
let cssText = null;
function pageCss() {
  cssText ??= collectCss().catch((err) => {
    console.error("plugin frames: the page's stylesheets did not read", err);
    return "";
  });
  return cssText;
}

async function collectCss() {
  const rules = [];
  const walk = (sheet) => {
    let list;
    try {
      list = sheet.cssRules;
    } catch {
      return;
    }
    for (const rule of list ?? []) {
      if (rule.styleSheet) walk(rule.styleSheet);
      else rules.push(inlineUrls(rule.cssText, sheet.href ?? location.href));
    }
  };
  for (const sheet of document.styleSheets ?? []) walk(sheet);
  return (await Promise.all(rules)).join("\n");
}

const fetched = new Map(); // absolute URL -> Promise<data: URL>
async function inlineUrls(text, base) {
  const found = [...text.matchAll(/url\(\s*(["']?)([^"')]+)\1\s*\)/g)].filter((m) => !m[2].startsWith("data:"));
  for (const m of found) {
    const href = new URL(m[2], base).href;
    if (!fetched.has(href)) fetched.set(href, dataUrl(href));
    text = text.replace(m[0], `url("${await fetched.get(href)}")`);
  }
  return text;
}

async function dataUrl(href) {
  const resp = await fetch(href);
  const bytes = new Uint8Array(await resp.arrayBuffer());
  let binary = "";
  for (let i = 0; i < bytes.length; i += 0x8000) binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  const mime = resp.headers.get("content-type") || "application/octet-stream";
  return `data:${mime};base64,${btoa(binary)}`;
}

// Whether the page is the phone layout (`html.phone`, pair.js).
function phone() {
  return document.documentElement?.classList?.contains?.("phone") === true;
}

function pageTheme() {
  return document.documentElement?.getAttribute?.("data-theme") ?? null;
}

// Settings sets the page's `data-theme`, and every frame follows it, as it
// follows the window's height (a frame's own `vh` is its own height).
let watching = false;
function watchTheme() {
  if (watching) return;
  watching = true;
  globalThis.addEventListener?.("resize", () => {
    for (const rec of frames) if (rec.seen) post(rec, { type: "viewport", height: globalThis.innerHeight });
  });
  if (typeof MutationObserver !== "function" || !document.documentElement) return;
  new MutationObserver(() => {
    const theme = pageTheme();
    for (const rec of frames) if (rec.seen) post(rec, { type: "theme", theme });
  }).observe(document.documentElement, { attributes: true, attributeFilter: ["data-theme"] });
}

// ---- What runs plugin code: invokes on the main frame ----------------------

let nextInvoke = 1;
// Runs one of the main frame's actions or slash commands: answers a
// promise of `{error}` that never rejects, and flashes a failure under
// `label`.
function invoke(entry, what, index, label, args) {
  const rec = entry.main;
  if (!rec || !live(rec)) {
    say(`${nameOf(entry)} is turned off`);
    return Promise.resolve({ error: "turned off" });
  }
  const id = nextInvoke++;
  // Only a person's click or Enter invokes an action or a command.
  rec.invokedAt = Date.now();
  return new Promise((resolve) => {
    rec.invokes.set(id, (error) => {
      if (error) {
        console.error(`plugin ${entry.row.id}: ${label} failed: ${error}`);
        say(`${label}: ${error}`);
      }
      resolve({ error });
    });
    post(rec, { type: "invoke", id, what, index, args });
  });
}

// A failure flashed in the main window.
function say(text) {
  try {
    flash(text, { error: true });
  } catch {
    // No page to flash on (a test); the caller's log stands.
  }
}

// ---- Slots ---------------------------------------------------------------

// The plugins whose slots, commands and events are live, in list order.
function liveEntries() {
  return [...entries.values()].filter((entry) => entry.active && entry.descriptor);
}

// A core hook point: `el` is kept for `slot` ("sidebar", "tab", "pane",
// "header", "composer") and redrawn whenever a plugin loads, is disabled
// or is enabled, `onRedraw()` called after each. For "pane", `panel(title,
// {onExpand, onClose})` is the right column's own panel builder, answering
// `{el, body}`. Answers `el`, so a caller mounts it in one line.
export function mountPluginSlot(slot, el, panel, onRedraw) {
  el.classList.add("plugin-slot", `plugin-slot-${slot}`);
  mounts.set(slot, { el, panel, onRedraw });
  redrawSlot(slot);
  return el;
}

// A core hook point (sidebar.js): the plugin whose tab the
// sidebar shows, or null for Sessions. Each tab frame hears whether it is
// the one shown (its runtime says so to `onVisible` on a change alone).
export function setPluginTab(id) {
  shownTab = id ?? null;
  for (const rec of frames) if (rec.slot === "tab" && rec.seen && live(rec)) post(rec, { type: "visible", visible: tabShown(rec) });
}

// What a frame's `onVisible` reads: a tab frame whether its tab is shown,
// every other frame true.
function tabShown(rec) {
  return rec.slot !== "tab" || rec.entry.row.id === shownTab;
}

function redrawSlots() {
  for (const slot of mounts.keys()) redrawSlot(slot);
}

// A plugin's node is built once per start and never detached after that,
// since moving a frame reloads it: a node that stays keeps its place, one
// that goes is removed and a new one goes in before the next that stays.
function redrawSlot(slot) {
  const { el, panel, onRedraw } = mounts.get(slot);
  const want = [];
  for (const entry of liveEntries()) {
    if (!entry.nodes.has(slot)) entry.nodes.set(slot, buildSlot(slot, entry, panel));
    const node = entry.nodes.get(slot);
    if (node) want.push(node);
  }
  for (const child of [...el.children]) if (!want.includes(child)) child.remove();
  let next = null;
  for (let i = want.length - 1; i >= 0; i -= 1) {
    if (want[i].parentNode !== el) el.insertBefore(want[i], next);
    next = want[i];
  }
  onRedraw?.();
}

function buildSlot(slot, entry, panel) {
  return slotNode(slot, handle(entry), panel);
}

// The classes a slot's root carries in its frame, outermost first.
const WRAPS = {
  sidebar: ["plugin-section-body"],
  tab: ["plugin-tab-body"],
  pane: ["plugin-pane", "panel-body"],
  "chat-empty": ["plugin-chat-body"],
  "chat-end": ["plugin-chat-body"],
};

// ---- The chat slots: the transcript of the session on screen ------------

// The element holding both, last in the transcript, and its two mounts.
const chat = { el: null, empty: null };

// A core hook point (app.js, at every session it puts on screen): draws a
// fresh `chat-empty` and `chat-end` for the session on screen as the
// transcript's last child, which nothing moves: the transcript adds its
// lines before it (`transcriptAppend`).
export function mountChatSlots(container) {
  for (const entry of entries.values()) {
    for (const slot of ["chat-empty", "chat-end"]) {
      const node = entry.nodes.get(slot);
      entry.nodes.delete(slot);
      for (const rec of [...frames]) if (rec.entry === entry && rec.slot === slot) dropFrame(rec);
      node?.remove();
    }
  }
  chat.el?.remove();
  const el = document.createElement("div");
  el.className = "plugin-chat";
  const empty = document.createElement("div");
  const end = document.createElement("div");
  el.append(empty, end);
  container.appendChild(el);
  Object.assign(chat, { el, empty });
  mountPluginSlot("chat-empty", empty);
  mountPluginSlot("chat-end", end);
}

// A core hook point (transcript.js, at each user item it draws, a replayed
// one included): the session holds a message, so `chat-empty` hides.
export function noteChatUser() {
  if (chat.empty) chat.empty.hidden = true;
}

// Where the transcript puts a new top level line: before the chat slots,
// so they stay last without moving (a moved frame reloads).
export function transcriptAppend(container, el) {
  if (chat.el && chat.el.parentNode === container) container.insertBefore(el, chat.el);
  else container.appendChild(el);
  return el;
}

// The transcript's last line, the chat slots aside.
export function lastTranscriptLine(container) {
  const last = container.lastElementChild;
  if (last && last === chat.el) return previousElement(last);
  return last;
}

// What plugin-slots.js needs of an entry.
function handle(entry) {
  const { row, descriptor } = entry;
  return {
    id: row.id,
    name: nameOf(entry),
    descriptor,
    // An action's own icon, else the manifest's.
    icon: (file) => iconUrl(entry, typeof file === "string" ? file : row.ui?.icon),
    // Draws `slot`'s frame into `body`: answers its failure's words or null.
    frame: (slot, body, onLost) =>
      drawFrame(entry, slot, body, { wrap: WRAPS[slot] ?? ["plugin-section-body"] }, ["pane", "tab"].includes(slot) ? slot : "section", onLost),
    run: (slot, index, label) => invoke(entry, slot, index, label),
  };
}

// A bundle file as a URL kept for the page's life, so a redraw never mints
// another; null when there is none or it did not load, and a miss is not
// kept, so the next ask (after an enable) fetches it again. The icon is
// drawn by this page as a CSS mask, so no plugin code runs for it.
function iconUrl(entry, file) {
  if (typeof file !== "string") return Promise.resolve(null);
  if (!entry.icons.has(file)) {
    let url;
    try {
      url = api.pluginAsset(entry.row.id, ownPath(file)).then((a) => a.url ?? null, () => null);
    } catch {
      url = Promise.resolve(null);
    }
    entry.icons.set(file, url);
    url.then((got) => got || entry.icons.delete(file));
  }
  return entry.icons.get(file);
}

// A core hook point for the composer's "/" menu: every live plugin's
// commands, `run(args)` never rejecting.
export function pluginSlashCommands() {
  const out = [];
  for (const entry of liveEntries()) {
    for (const { index, name, description } of entry.descriptor.slashCommands) {
      out.push({
        name,
        description,
        plugin: entry.row.id,
        pluginName: nameOf(entry),
        // A menu row kept past a disable runs nothing.
        run: (args) => invoke(entry, "slash", index, `/${name}`, args ?? ""),
      });
    }
  }
  return out;
}

// A core hook point for the item streams: one item of `kind` in `session`
// (a session stream's item, or the firehose's `session.changed` and
// `session.deleted`), to every live frame that subscribed to that kind or
// "*".
// Whether a live frame takes `kind`, or with no
// kind any session item beyond the host's own, so app.js can keep a
// session's stream for it and skip what nobody reads.
const HOST_KINDS = new Set(["active-session", "session.changed", "session.deleted"]);
export function pluginWants(kind = null) {
  for (const rec of frames) {
    if (!live(rec)) continue;
    if (kind == null ? [...rec.kinds].some((k) => !HOST_KINDS.has(k)) : rec.kinds.has(kind) || rec.kinds.has("*")) return true;
  }
  return false;
}

export function emitPluginItem(kind, data, session) {
  pruneFrames();
  for (const rec of [...frames]) {
    if (rec.seen && rec.frame.contentWindow == null) {
      // A frame its slot's element took out of the page (a transcript
      // that switched sessions) is gone for good.
      frames.delete(rec);
      continue;
    }
    if (!live(rec) || !(rec.kinds.has(kind) || rec.kinds.has("*"))) continue;
    post(rec, { type: "event", kind, data, session });
  }
}

// ---- Transcript items ----------------------------------------------------

// `omnix::plugin::RESERVED_IDS`, which dev/plugins_test.mjs checks against
// the crate: no plugin id is one of these or starts with one before a
// dash, so a kind with such a head is core (`omnix::plugin::kind_owner`).
export const RESERVED = [
  "agent", "approval", "assistant", "checkpoint", "compaction", "context",
  "decision", "error", "fork", "reasoning", "reminder", "route", "session",
  "text", "tool", "turn", "usage", "user", "apply", "approve", "browser",
  "computer", "grep", "image", "list", "mcp", "read", "recall", "remember",
  "run", "skill", "skills", "spawn", "sessions",
];

function reserved(id) {
  return RESERVED.some((word) => id === word || id.startsWith(`${word}-`));
}

// For the transcript: a renderer for a plugin's declared log kind (a frame
// of its own while the plugin is started and renders that kind, else the
// generic fallback). A kind shaped `<id>.<name>` whose plugin is not in
// the list (the list did not load, or this build lacks it) draws the
// generic fallback under its id. Null for any other kind.
export function pluginRenderer(kind) {
  const entry = entries.get(kindOwner.get(kind));
  if (entry) {
    const own = entry.active && (entry.row.log_kinds ?? []).includes(kind) && entry.descriptor?.renderers.includes(kind);
    return (data, el) => {
      noteItem(kind, data, el);
      if (!own) genericItem(entry.row, kind, data, el);
      else if (el.isConnected === false) pendingItems.add(el);
      else runItem(entry, kind, data, el);
    };
  }
  const id = /^([a-z0-9-]{1,32})\.[^.]/.exec(kind)?.[1];
  if (!id || reserved(id)) return null;
  // Before the plugin list answers (boot does not wait for it): drawn
  // generic, and kept, so the list's arrival draws it again.
  return (data, el) => {
    noteItem(kind, data, el);
    drawn.get(el).early = true;
    genericItem({ id, name: id }, kind, data, el);
  };
}

// Every plugin item the transcript holds,
// on the page or in a page held behind "Load earlier messages", so a
// redraw reaches both; and the items drawn off the page, whose run frames
// open when their page joins it (a frame built off the page never loads,
// and its renderer's wait would draw the item generic for good).
const itemEls = new Set();
const pendingItems = new Set();

function noteItem(kind, data, el) {
  if (!drawn.has(el)) drawn.set(el, { data, hostClass: el.className, early: false });
  el.dataset.pluginKind = kind;
  itemEls.add(el);
}

// The transcript put lines on the page: their waiting items draw now, in
// the order they were drawn.
export function attachPluginItems() {
  for (const el of [...pendingItems]) {
    if (el.isConnected === false) continue;
    pendingItems.delete(el);
    const item = drawn.get(el);
    if (item) pluginRenderer(el.dataset.pluginKind)?.(item.data, el);
  }
}

// A session switch: the transcript's items go with it.
export function forgetPluginItems() {
  itemEls.clear();
  pendingItems.clear();
}

// ---- Item runs: one frame per run of a plugin's items in a row ----------

// el -> its run: {entry, gen, rec, els, items, cap, sent, more}. The first
// el holds the frame and the "Show more" button; the others are hidden.
const runs = new WeakMap();

function previousElement(el) {
  if (el.previousElementSibling !== undefined) return el.previousElementSibling;
  const kids = el.parentNode?.children ?? [];
  return kids[kids.indexOf(el) - 1] ?? null;
}

// Draws one item of a kind the plugin renders: it joins the run the line
// before it ends, or starts one.
function runItem(entry, kind, data, el) {
  const prev = previousElement(el);
  const run = prev ? runs.get(prev) : null;
  if (run && run.entry === entry && run.gen === entry.gen && run.els.at(-1) === prev && (run.folded || frames.has(run.rec))) {
    joinRun(run, kind, data, el);
    return;
  }
  const fresh = { entry, gen: entry.gen, els: [el], items: [{ kind, data }], cap: RUN_CAP.items, sent: 0, more: null, folded: false, show: null };
  runs.set(el, fresh);
  openRun(fresh);
}

// entry -> its runs with a live frame, oldest first.
const liveRuns = new WeakMap();

// Gives `run` a frame, folding the plugin's oldest live run first when it
// already has `RUN_CAP.frames`; a run whose line left the page no longer
// counts.
function openRun(run) {
  const { entry } = run;
  const open = (liveRuns.get(entry) ?? []).filter((r) => frames.has(r.rec) && r.rec.frame.isConnected !== false && r !== run);
  while (open.length >= RUN_CAP.frames) foldRun(open.shift());
  open.push(run);
  liveRuns.set(entry, open);
  const el = run.els[0];
  run.folded = false;
  run.show?.remove();
  run.show = null;
  run.sent = 0;
  run.rec = makeFrame(entry, "items", { wrap: [drawn.get(el)?.hostClass ?? el.className], run });
  run.rec.lost = () => unrun(run, 0, "all");
  el.prepend(run.rec.frame);
  const rec = run.rec;
  within(rec.done, "its renderer").then(({ error }) => error, reasonOf).then((error) => {
    if (error && !run.folded && run.rec === rec && runs.get(run.els[0]) === run) unrun(run, 0, "all");
  });
  showMore(run);
}

// A folded run keeps its lines and items; its frame goes, and "Show <n>
// items from <plugin>" on its first line opens it again.
function foldRun(run) {
  if (frames.has(run.rec)) dropFrame(run.rec);
  run.folded = true;
  run.more?.remove();
  run.more = null;
  run.show = document.createElement("button");
  run.show.type = "button";
  run.show.className = "plugin-run-more plugin-run-show";
  run.show.addEventListener("click", () => openRun(run));
  run.els[0].appendChild(run.show);
  foldLabel(run);
}

function foldLabel(run) {
  if (run.show) run.show.textContent = `Show ${run.items.length} ${run.items.length === 1 ? "item" : "items"} from ${nameOf(run.entry)}`;
}

function joinRun(run, kind, data, el) {
  el.hidden = true;
  run.els.push(el);
  run.items.push({ kind, data });
  runs.set(el, run);
  if (run.folded) {
    foldLabel(run);
    return;
  }
  sendRun(run);
  showMore(run);
}

// Posts what the run holds under its cap and has not sent yet.
function sendRun(run) {
  if (!run.rec.seen || !frames.has(run.rec)) return;
  const upto = Math.min(run.items.length, run.cap);
  if (upto <= run.sent) return;
  post(run.rec, { type: "items", from: run.sent, items: run.items.slice(run.sent, upto) });
  run.sent = upto;
}

// "Show <n> more" under the run's frame while items wait past its cap.
function showMore(run) {
  const waiting = run.items.length - run.cap;
  if (waiting <= 0) {
    run.more?.remove();
    run.more = null;
    return;
  }
  if (!run.more) {
    run.more = document.createElement("button");
    run.more.type = "button";
    run.more.className = "plugin-run-more";
    run.more.addEventListener("click", () => {
      run.cap += RUN_CAP.items;
      sendRun(run);
      showMore(run);
    });
    run.els[0].appendChild(run.more);
  }
  run.more.textContent = `Show ${Math.min(waiting, RUN_CAP.items)} more`;
}

// An item whose renderer failed ends its run there: the frame keeps the
// items before it, it draws the generic item on its own line, and the
// items after it are drawn again, so they start a run of their own.
function runDrawn(run, index, error) {
  if (!error || runs.get(run.els[index]) !== run) return;
  unrun(run, index, "renderer");
}

// Ends `run` at `index`: the lines from there on leave it and draw again.
// For a renderer that failed (`renderer`) the first of them is generic and
// the others go through the renderer, so they form a run of their own; for
// a frame that failed or was dropped (`all`) every one is generic.
function unrun(run, index, why) {
  const leaving = run.els.splice(index);
  const items = run.items.splice(index);
  run.cap = Math.max(run.cap, run.els.length);
  run.sent = Math.min(run.sent, run.els.length);
  if (run.els.length === 0) {
    if (frames.has(run.rec)) dropFrame(run.rec);
    run.more?.remove();
    run.more = null;
    run.show?.remove();
    run.show = null;
  } else {
    if (frames.has(run.rec)) post(run.rec, { type: "truncate", length: index });
    showMore(run);
  }
  leaving.forEach((el, i) => {
    runs.delete(el);
    const { kind, data } = items[i];
    el.hidden = false;
    el.className = drawn.get(el)?.hostClass ?? el.className;
    el.replaceChildren();
    if (why === "all" || i === 0) genericItem(run.entry.row, kind, data, el);
    else pluginRenderer(kind)(data, el);
  });
}

// Each plugin item drawn, with its data and the classes the transcript gave
// it, so a toggle draws it again in place: its own renderer once an enable
// started the plugin, the generic fallback on a disable.
const drawn = new WeakMap();

function redrawItems(entry) {
  const kinds = new Set(entry.row.log_kinds ?? []);
  for (const el of [...itemEls]) {
    const kind = el.dataset.pluginKind;
    const item = drawn.get(el);
    if (!kinds.has(kind) || !item) continue;
    item.early = false;
    pendingItems.delete(el);
    runs.delete(el);
    el.hidden = false;
    el.className = item.hostClass;
    el.replaceChildren();
    pluginRenderer(kind)(item.data, el);
  }
}

// Draws one plugin item with `own`, the plugin's renderer, and falls back
// to the generic view, on the element's own classes, when there is none or
// it throws or rejects.
export function drawItem(row, own, kind, data, el) {
  if (!own) return genericItem(row, kind, data, el);
  const hostClass = el.className;
  const fallback = (err) => {
    console.error(`plugin ${row.id} failed to render ${kind}`, err);
    el.className = hostClass;
    el.replaceChildren();
    genericItem(row, kind, data, el);
  };
  try {
    const out = own(data, el);
    if (typeof out?.then === "function") out.then(null, fallback);
  } catch (err) {
    fallback(err);
  }
}

// A plugin item nothing else draws: the plugin's name and the kind's own
// word, then each field as a label and a readable value, never raw JSON.
export function genericItem(row, kind, data, el) {
  el.classList.add("plugin-item");
  const head = document.createElement("div");
  head.className = "plugin-item-head";
  head.textContent = `${row.name ?? row.id}: ${humanize(kind.slice(row.id.length + 1))}`;
  el.appendChild(head);
  if (data && typeof data === "object" && !Array.isArray(data)) {
    const list = document.createElement("dl");
    list.className = "plugin-item-fields";
    for (const [key, value] of Object.entries(data)) {
      const dt = document.createElement("dt");
      dt.textContent = humanize(key);
      const dd = document.createElement("dd");
      dd.textContent = readable(value);
      list.append(dt, dd);
    }
    el.appendChild(list);
  } else if (data != null) {
    const p = document.createElement("div");
    p.className = "plugin-item-fields";
    p.textContent = readable(data);
    el.appendChild(p);
  }
}

function humanize(word) {
  const text = String(word).replace(/[._-]+/g, " ").trim();
  return text ? text[0].toUpperCase() + text.slice(1) : "";
}

export function readable(value) {
  if (value == null) return "none";
  if (Array.isArray(value)) return value.map(readable).join(", ");
  if (typeof value === "object") {
    return Object.entries(value)
      .map(([k, v]) => `${humanize(k)} ${readable(v)}`)
      .join("; ");
  }
  return String(value);
}

// ---- Settings > Plugins ----------------------------------------------------

// One card per plugin with its switch, and under it its own settings
// panel (a frame), or a plain form over its scalar settings.
export async function renderPluginsSettings(el) {
  const list = document.createElement("div");
  list.className = "plugin-list";
  el.appendChild(list);
  await fillPluginList(list);
}

async function fillPluginList(list) {
  const { rows, error } = await loadPlugins();
  const cards = await Promise.all(rows.map(pluginCard));
  if (rows.length === 0) {
    const empty = document.createElement("p");
    empty.className = "plugin-empty";
    empty.textContent = error ? `The plugin list did not load: ${error}` : "No plugins in this build.";
    cards.push(empty);
  }
  list.replaceChildren(...cards);
}

// A toggle changes only its own card: the switch takes the server's answer
// (or flips back with the reason under it), and the card's body is drawn or
// emptied. Every other card, its unsaved edits and the focused switch stay
// as they are. The switch is marked busy rather than disabled while the
// request runs, since disabling a focused control drops focus to <body>.
async function pluginCard(row) {
  const card = document.createElement("section");
  card.className = "plugin-card";
  const head = document.createElement("div");
  head.className = "plugin-card-head";

  const title = document.createElement("div");
  title.className = "plugin-card-title";
  const name = document.createElement("span");
  name.textContent = row.name ?? row.id;
  const version = document.createElement("span");
  version.className = "plugin-card-version";
  version.textContent = row.version ? `v${row.version}` : "";
  title.append(name, version);

  const toggle = document.createElement("input");
  toggle.type = "checkbox";
  toggle.className = "settings-switch plugin-card-toggle";
  toggle.checked = !!row.enabled;
  toggle.setAttribute("aria-label", `${row.name ?? row.id} enabled`);
  head.append(title, toggle);

  const desc = document.createElement("p");
  desc.className = "plugin-card-desc";
  desc.textContent = row.description ?? "";
  const note = document.createElement("p");
  note.className = "plugin-card-note";
  const body = document.createElement("div");
  body.className = "plugin-card-body";
  card.append(head, desc, note, body);

  let icon = null;
  // Each fill draws into a fresh state: a panel frame an older fill made
  // and is still waiting on writes nothing once a newer one started.
  let fills = 0;
  // Draws what an enabled plugin shows (its icon, its load error, its panel
  // or form) and clears it for a disabled one.
  const fill = async () => {
    const mine = ++fills;
    const entry = entries.get(row.id);
    icon?.remove();
    icon = await iconFor(row);
    if (mine !== fills) return;
    if (icon) title.prepend(icon);
    // The switch keeps the row's true state; this line carries a failure.
    note.textContent = row.enabled && entry?.error ? `${row.name ?? row.id} failed to load: ${entry.error}` : "";
    body.replaceChildren();
    if (!row.enabled) return;
    try {
      if (entry?.active && entry.descriptor?.settings) {
        // Not waited on: a card is put in the page only once it is built,
        // and a frame loads only once it is in the page.
        const lost = (reason) => {
          if (mine !== fills) return;
          note.textContent = reason;
          body.replaceChildren();
        };
        drawFrame(entry, "settings", body, { wrap: ["plugin-card-body"] }, "settings panel", lost).then((error) => {
          if (error && mine === fills) note.textContent = error;
        });
      } else {
        await genericSettings(row, body);
      }
    } catch (err) {
      if (mine === fills) note.textContent = reasonOf(err);
    }
  };

  let busy = false;
  toggle.addEventListener("change", async () => {
    if (busy) return;
    busy = true;
    toggle.setAttribute("aria-busy", "true");
    const want = toggle.checked;
    let failure = null;
    try {
      const answer = await api.pluginRequest("POST", `/plugins/${row.id}/${want ? "enable" : "disable"}`, {});
      row.enabled = !!answer?.enabled;
      // The transcript reads the list's row, which may be another object.
      const entry = entries.get(row.id);
      if (entry) {
        entry.row.enabled = row.enabled;
        // An enable from the card is the one retry a failed start gets.
        if (row.enabled) entry.failed = false;
      }
    } catch (err) {
      failure = reasonOf(err);
    }
    toggle.checked = !!row.enabled;
    // Loads a newly enabled bundle or sets a disabled one aside.
    await loadPlugins();
    await fill();
    if (failure) note.textContent = failure;
    toggle.removeAttribute("aria-busy");
    busy = false;
  });

  await fill();
  return card;
}

// A failure's words for a note: the server's reason, else the error's own
// message without its "Error:" prefix.
function reasonOf(err) {
  return err?.reason ?? err?.message ?? String(err);
}

// The card's manifest icon, enabled or not, so the card keeps its shape;
// the server answers no bundle file while a plugin is disabled, so one
// never loaded then holds its place blank.
async function iconFor(row) {
  const entry = entries.get(row.id);
  if (!entry || typeof row.ui?.icon !== "string") return null;
  return maskIcon(await iconUrl(entry, row.ui.icon), "plugin-card-icon");
}

// A plain form over the settings' strings, numbers and switches; nothing
// at all when the plugin has none.
async function genericSettings(row, body) {
  const settings = (await api.pluginRequest("GET", `/plugins/${row.id}/settings`)) ?? {};
  const scalars = Object.entries(settings).filter(([, v]) => ["string", "number", "boolean"].includes(typeof v));
  if (scalars.length === 0) return;
  const form = document.createElement("form");
  form.className = "plugin-settings-form";
  const inputs = new Map();
  for (const [key, value] of scalars) {
    const label = document.createElement("label");
    const text = document.createElement("span");
    text.textContent = humanize(key);
    const input = document.createElement("input");
    if (typeof value === "boolean") {
      // The settings pane's one switch, beside its label.
      input.type = "checkbox";
      input.className = "settings-switch";
      input.checked = value;
      label.className = "plugin-settings-switch";
    } else {
      input.type = typeof value === "number" ? "number" : "text";
      input.value = String(value);
    }
    inputs.set(key, { input, kind: typeof value });
    label.append(text, input);
    form.appendChild(label);
  }
  const save = document.createElement("button");
  save.type = "submit";
  save.className = "dialog-button";
  save.textContent = "Save";
  const status = document.createElement("span");
  status.className = "plugin-settings-status";
  form.append(save, status);
  form.addEventListener("submit", async (e) => {
    e.preventDefault();
    // Only the keys edited here, so a default a later release changes still
    // reaches every key this user never touched.
    const edited = {};
    for (const [key, { input, kind }] of inputs) {
      const value = kind === "boolean" ? input.checked : kind === "number" ? Number(input.value) : input.value;
      // An empty number field would post 0, and text NaN (null in JSON).
      if (kind === "number" && (input.value.trim() === "" || !Number.isFinite(value))) {
        status.textContent = `${humanize(key)} needs a number`;
        return;
      }
      if (value !== settings[key]) edited[key] = value;
    }
    try {
      if (Object.keys(edited).length > 0) {
        await api.pluginRequest("POST", `/plugins/${row.id}/settings`, edited);
        Object.assign(settings, edited);
      }
      status.textContent = "Saved";
    } catch (err) {
      status.textContent = reasonOf(err);
    }
  });
  body.appendChild(form);
}

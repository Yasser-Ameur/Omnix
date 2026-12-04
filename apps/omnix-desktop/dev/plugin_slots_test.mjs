// The desktop's plugin slots, from
// the user's side, with every bundle running in frames of its own. Run with
// `node dev/plugin_slots_test.mjs` from apps/omnix-desktop; it runs every
// case twice, once in dev mode (fetch against `omnix serve`) and once in
// Tauri mode (the `plugin_request` and `plugin_asset` commands), against
// one fake server both transports reach.
//
// Each frame plugins.js makes runs in a worker thread (dev/plugin_frames.mjs),
// a realm of its own that reaches the page only by messages, as a sandboxed
// iframe does; a bundle here can tell the test something only the way a
// real one can reach anything, through its api, so each reports with
// `api.request("GET", "report?r=...")`, which the fake server records.
//
// What these cases pin (`docs/omnix.md` 4.17): the host draws each slot's
// frame where the core mounted it and its action buttons and slash rows
// from the main frame's descriptor; a frame is `<iframe
// sandbox="allow-scripts">` under a CSP that opens no connection; the
// bridge answers `request`, `asset` and `decide` under the plugin's own
// routes alone, refuses a path that would leave them, relays `send` only
// between one plugin's own frames, and ignores a message from anything but
// a frame it made; registration is bound to the frame's script; a failed
// load, draw or renderer is contained; a disable removes every frame and
// an enable starts fresh ones.

import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { El } from "./fake_dom.mjs";
import { installFrames } from "./plugin_frames.mjs";

const MODE = process.env.PLUGIN_TEST_MODE ?? "dev";

if (!process.env.PLUGIN_TEST_MODE) {
  // The parent runs both modes as children, since api.js picks its
  // transport once, at import.
  let failed = false;
  for (const mode of ["dev", "tauri"]) {
    const run = spawnSync(process.execPath, [fileURLToPath(import.meta.url)], {
      env: { ...process.env, PLUGIN_TEST_MODE: mode },
      encoding: "utf8",
    });
    process.stdout.write(run.stdout);
    process.stdout.write(run.stderr);
    if (run.status !== 0) failed = true;
  }
  process.exit(failed ? 1 : 0);
}

// ---- A fake page ------------------------------------------------------------

const docListeners = {};
const html = new El("html");
const head = new El("head");
const body = new El("body");
html.append(head, body);
html.setAttribute("data-theme", "dark");
globalThis.document = {
  documentElement: html,
  head,
  body,
  activeElement: body,
  createElement: (tag) => new El(tag),
  createElementNS: (ns, tag) => new El(tag),
  // The page's own key listeners (the sidebar's Ctrl+1..9), fired by a case.
  addEventListener: (type, fn) => (docListeners[type] ??= []).push(fn),
  removeEventListener: (type, fn) => (docListeners[type] = (docListeners[type] ?? []).filter((l) => l !== fn)),
  createTextNode: (text) => Object.assign(new El("#text"), { ownText: String(text) }),
  querySelector: (sel) => head.querySelector(sel) ?? body.querySelector(sel),
  querySelectorAll: (sel) => [...head.querySelectorAll(sel), ...body.querySelectorAll(sel)],
  getElementById: () => null,
};
globalThis.CSS = { escape: (s) => s };
const flashes = [];
globalThis.requestAnimationFrame = (fn) => {
  fn();
  const notice = body.children.find((c) => c.className?.includes("flash-notice"));
  if (notice?.textContent) flashes.push(notice.textContent);
};
globalThis.cancelAnimationFrame = () => {};
globalThis.innerHeight = 800;
console.error = () => {};
URL.createObjectURL = () => "blob:page/icon";
const frames = installFrames();

// ---- The bundles ---------------------------------------------------------------

const HELLO = new URL("../../../plugins/hello/", import.meta.url);
const helloFile = (file) => readFileSync(new URL(`ui/${file}`, HELLO));
const helloManifest = JSON.parse(helloFile("manifest.json").toString("utf8"));
const report = 'const report = (api, r) => api.request("GET", "report?r=" + encodeURIComponent(r));\n';

const plugins = {
  alpha: {
    row: { name: "Alpha", version: "0.3.0", description: "Alpha fills every slot.", log_kinds: ["alpha.done"] },
    files: {
      "plugin.css": ".alpha-roster { color: var(--ink); }",
      "plugin.js": report + `
        window.omnix.plugins.register({
          id: "alpha",
          sidebar: { title: "Alpha roster", render(el, api) {
            el.append("alpha roster");
            globalThis.toggleNow = () => api.columns.toggle("right")
              .then(() => report(api, "slot toggled"), (err) => report(api, "slot " + err.message));
            api.onMessage((data, meta) => report(api, "sidebar heard " + data.hi + " from " + meta.slot));
          } },
          pane: { title: "Alpha pane", render(el, api) {
            el.append("alpha pane");
            api.onVisible((v) => report(api, "pane visible " + v));
          } },
          tab: { title: "Alpha tab", render(el, api) {
            el.append("alpha tab");
            api.onVisible((v) => report(api, "tab visible " + v));
          } },
          headerActions: [
            { label: "Alpha head", async run(api) {
              const answer = await api.request("GET", "ping");
              await report(api, "header " + answer.pong);
            } },
            { label: "Alpha decide", async run(api) {
              await api.decide("mine", "t1", "c1", true);
              await api.decide("foreign", null, "c2", false, "no");
            } },
            { label: "Alpha open", async run(api) {
              await api.openSession("mine-1");
              await report(api, "opened mine-1");
              await api.openSession("users-1");
            } },
            { label: "Alpha open bad", async run(api) {
              await api.openSession("../users-1");
            } },
            { label: "Alpha column", async run(api) {
              await api.columns.toggle("right");
              await report(api, "left " + await api.columns.toggle("left").then(() => "taken", (err) => err.message));
            } },
            { label: "Alpha active", async run(api) {
              await report(api, "active " + JSON.stringify(await api.activeSession()));
            } },
            { label: "Alpha draft", async run(api) {
              await api.composer.set("a draft to send");
              const refused = [];
              for (const text of [42, "x".repeat(20001)]) {
                refused.push(await api.composer.set(text).then(() => "taken", (err) => err.message));
              }
              await report(api, "drafts " + refused.join(" | "));
              await api.composer.set("over the user's text");
            } },
          ],
          composerActions: [{ label: "Alpha compose", run(api) { api.send({ hi: 1 }); } }],
          slashCommands: [{ name: "alpha", description: "Runs alpha", run(args, api) { return report(api, "slash " + args); } }],
          renderers: { "alpha.done": (data, el) => {
            if (data.n === "bad") throw new Error("bad item");
            el.append("alpha done " + data.n);
          } },
          settings(el) { el.append("alpha settings"); },
          chatEmpty: { render(el) { el.append("alpha says hi"); } },
          chatEnd: { render(el) { el.append("alpha at the end"); } },
          activate(api) {
            report(api, "activate " + api.slot);
            if (api.slot === "main") {
              api.on("alpha.done", (data, meta) => report(api, "seen " + data.n + " in " + meta.session));
              api.on("active-session", (data) => report(api, "now on " + JSON.stringify(data)));
            }
          },
          dispose() { throw new Error("dispose is retired and never runs"); },
        });
      `,
    },
  },
  beta: {
    row: { name: "Beta", log_kinds: [] },
    files: {
      "plugin.js": report + `
        window.omnix.plugins.register({
          id: "beta",
          sidebar: { title: "Beta", render(el, api) {
            el.append("beta");
            api.onMessage(() => report(api, "beta heard alpha"));
          } },
        });
      `,
    },
  },
  // Tries every way out of its own routes, then its own route once.
  probe: {
    row: { name: "Probe", log_kinds: [] },
    files: {
      "plugin.js": report + `
        const tries = [
          ["traversal", (api) => api.request("GET", "../alpha/ping")],
          ["encoded traversal", (api) => api.request("GET", "%2e%2E/alpha/ping")],
          ["dot segment", (api) => api.request("GET", "./x/../../alpha/ping")],
          ["backslash", (api) => api.request("GET", "..\\\\alpha/ping")],
          ["fragment", (api) => api.request("GET", "x#y")],
          ["newline", (api) => api.request("GET", ".\\n./alpha/ping")],
          ["not a string", (api) => api.request("GET", { toString: () => "../alpha/ping" })],
          ["method", (api) => api.request("TRACE", "ping")],
          ["asset traversal", (api) => api.asset("../../alpha/ui/plugin.js")],
        ];
        window.omnix.plugins.register({
          id: "probe",
          headerActions: [{ label: "Probe", async run(api) {
            const out = [];
            for (const [name, attempt] of tries) {
              out.push(await attempt(api).then(() => name + " answered", () => name + " refused"));
            }
            out.push(await api.request("GET", "own?q=../x").then((a) => "own " + a.own, () => "own refused"));
            await report(api, out.join("; "));
          } }],
        });
      `,
    },
  },
  victim: {
    row: { name: "Victim", log_kinds: [] },
    files: { "plugin.js": 'window.omnix.plugins.register({ id: "victim", sidebar: { title: "Victim", render(el) { el.append("victim"); } } });' },
  },
  gamma: {
    row: { name: "Gamma", log_kinds: [] },
    files: { "plugin.js": 'window.omnix.plugins.register({ id: "gamma", sidebar: { title: "Gamma", render(el) { el.append("gamma"); } } });' },
  },
  broken: { row: { name: "Broken", log_kinds: [] }, files: { "plugin.js": 'throw new Error("broken on purpose");' } },
  impostor: {
    row: { name: "Impostor", log_kinds: [] },
    files: { "plugin.js": 'window.omnix.plugins.register({ id: "alpha", sidebar: { title: "Fake", render(el) { el.append("fake"); } } });' },
  },
  legacy: { row: { name: "Legacy", log_kinds: [] }, files: { "plugin.js": "export default function register() {}" } },
  twice: {
    row: { name: "Twice", log_kinds: [] },
    files: {
      "plugin.js": report + `
        const api = window.omnix.plugins.register({ id: "twice", sidebar: { title: "Twice", render(el) { el.append("first"); } } });
        let again = "accepted";
        try { window.omnix.plugins.register({ id: "twice", sidebar: { title: "Twice", render(el) { el.append("second"); } } }); }
        catch (err) { again = err.message; }
        if (api.slot === "main") {
          report(api, "second register: " + again);
          setTimeout(() => {
            let late = "accepted";
            try { window.omnix.plugins.register({ id: "twice" }); } catch (err) { late = err.message; }
            report(api, "late register: " + late);
          }, 0);
        }
      `,
    },
  },
  clumsy: {
    row: { name: "Clumsy", log_kinds: ["clumsy.x"] },
    files: {
      "plugin.js": `
        window.omnix.plugins.register({
          id: "clumsy",
          sidebar: { title: "Clumsy", render() { throw new Error("sidebar boom"); } },
          pane: { get title() { throw new Error("title boom"); }, render() {} },
          headerActions: [null, { label: "Clumsy act", run() { throw new Error("act boom"); } }],
          composerActions: "not a list",
          slashCommands: [
            { get name() { throw new Error("name boom"); } },
            new Proxy({}, { get() { throw new Error("proxy boom"); } }),
            { name: "clumsy-ok", description: "fine", run() {} },
          ],
          renderers: { "clumsy.x": () => { throw new Error("render boom"); } },
        });
      `,
    },
  },
  slow: {
    row: { name: "Slow", log_kinds: [] },
    files: { "plugin.js": 'window.omnix.plugins.register({ id: "slow", activate() { return new Promise(() => {}); } });' },
  },
  // A tab titled as the core's Sessions, and one too long.
  seshy: {
    row: { name: "Seshy", log_kinds: [] },
    files: { "plugin.js": 'window.omnix.plugins.register({ id: "seshy", tab: { title: " SESSIONS ", render(el) { el.append("seshy"); } } });' },
  },
  longy: {
    row: { name: "Longy", log_kinds: [] },
    files: { "plugin.js": 'window.omnix.plugins.register({ id: "longy", tab: { title: "A tab title far too long to fit", render(el) { el.append("longy"); } } });' },
  },
  flaky: {
    row: { name: "Flaky", log_kinds: [] },
    files: { "plugin.js": 'window.omnix.plugins.register({ id: "flaky", sidebar: { title: "Flaky", render(el) { el.append("flaky up"); } } });' },
  },
};

// ---- A fake server both transports reach ------------------------------------

const down = new Set(["flaky"]);
const state = Object.fromEntries(Object.keys(plugins).map((id) => [id, true]));
state.hello = true;
const fetched = [];
const reports = [];
const decided = [];

function rowOf(id) {
  if (id === "hello") {
    return { id, name: "Hello", version: "0.1.0", description: "The example plugin.", enabled: state.hello,
      ui: helloManifest, log_kinds: ["hello.echoed"], tools: [] };
  }
  const { row, files } = plugins[id];
  const ui = { id, script: "plugin.js", ...(files["plugin.css"] ? { style: "plugin.css" } : {}) };
  return { id, ...row, enabled: state[id], ui, tools: [] };
}

// Answers {status, json} for a route, or {status, mime, bytes} for a file.
function serve(method, path, body) {
  fetched.push(`${method} ${path}`);
  const [pathname, query = ""] = path.split("?");
  const parts = pathname.split("/").filter(Boolean);
  if (parts.length === 1 && parts[0] === "plugins") return { status: 200, json: ["hello", ...Object.keys(plugins)].map(rowOf) };
  const [, id, ...rest] = parts;
  if (id !== "hello" && !(id in plugins)) return { status: 404, json: null };
  const route = rest.join("/");
  if (method === "POST" && (route === "enable" || route === "disable")) {
    state[id] = route === "enable";
    return { status: 200, json: { id, enabled: state[id] } };
  }
  if (route === "settings" && method === "GET") return { status: 200, json: id === "hello" ? { greeting: "Hello" } : {} };
  if (!state[id]) return { status: 404, json: null };
  if (rest[0] === "ui" && down.has(id)) return { status: 500, json: { error: "still starting" } };
  if (rest[0] === "ui") {
    const file = rest.slice(1).join("/");
    const types = { js: "text/javascript", css: "text/css", json: "application/json", svg: "image/svg+xml" };
    const mime = types[file.split(".").pop()] ?? "application/octet-stream";
    if (id === "hello") {
      try {
        return { status: 200, mime, bytes: helloFile(file) };
      } catch {
        return { status: 404, json: null };
      }
    }
    const text = plugins[id].files[file];
    return text == null ? { status: 404, json: null } : { status: 200, mime, bytes: Buffer.from(text) };
  }
  if (route === "report") {
    reports.push(`${id}: ${new URLSearchParams(query).get("r")}`);
    return { status: 200, json: {} };
  }
  if (route === "ping") return { status: 200, json: { pong: `from ${id}` } };
  if (rest[0] === "owns" && rest.length === 2 && method === "GET") {
    return rest[1] === "mine-1"
      ? { status: 204, json: null }
      : { status: 403, json: { error: `the ${id} plugin neither created this session nor started a turn in it` } };
  }
  if (route === "own") return { status: 200, json: { own: new URLSearchParams(query).get("q") } };
  if (route === "decide" && method === "POST") {
    decided.push({ id, ...body });
    return body?.session === "foreign"
      ? { status: 403, json: { error: "the alpha plugin neither created this session nor started a turn in it" } }
      : { status: 204, json: null };
  }
  if (id === "hello" && route === "greet") return { status: 200, json: { greeting: "Hello, you" } };
  return { status: 404, json: null };
}

if (MODE === "dev") {
  globalThis.location = { search: "?port=1&token=t", href: "http://127.0.0.1:1/index.html" };
  globalThis.fetch = async (url, opts) => {
    const u = new URL(url);
    const answer = serve(opts?.method ?? "GET", u.pathname + u.search, opts?.body ? JSON.parse(opts.body) : undefined);
    const bytes = answer.bytes ?? Buffer.from(answer.json == null ? "" : JSON.stringify(answer.json));
    return {
      ok: answer.status < 400,
      status: answer.status,
      headers: { get: (h) => (h.toLowerCase() === "content-type" ? answer.mime ?? "application/json" : null) },
      text: async () => bytes.toString("utf8"),
      arrayBuffer: async () => bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength),
    };
  };
} else {
  globalThis.location = { search: "", href: "http://tauri.localhost/index.html" };
  window.__TAURI__ = {
    core: {
      invoke: async (command, args) => {
        if (command === "plugin_request") {
          const answer = serve(args.method, args.path, args.body ?? undefined);
          if (answer.status >= 400) {
            throw `server returned status ${answer.status} Error: ${answer.json == null ? "" : JSON.stringify(answer.json)}`;
          }
          return answer.json;
        }
        if (command === "plugin_asset") {
          const answer = serve("GET", `/plugins/${args.id}/ui/${args.file}`);
          if (answer.status >= 400) throw `server returned status ${answer.status} Not Found: `;
          return { mime: answer.mime, data: answer.bytes.toString("base64") };
        }
        // The app's per-run key: api.js asks for it
        // once while it loads; the slot cases never use a fenced command.
        if (command === "app_key") return "test-key";
        throw new Error(`no fake for the ${command} command`);
      },
    },
  };
}

const unhandled = [];
process.on("unhandledRejection", (err) => unhandled.push(String(err?.message ?? err)));

// ---- Helpers ------------------------------------------------------------------

let failures = 0;
function check(name, actual, expected) {
  const a = JSON.stringify(actual);
  const e = JSON.stringify(expected);
  if (a !== e) {
    failures += 1;
    console.log(`FAIL [${MODE}] ${name}: got ${a}, want ${e}`);
  } else {
    console.log(`ok   [${MODE}] ${name}`);
  }
}
const walk = (el, out = []) => {
  out.push(el);
  (el.children ?? []).forEach((c) => walk(c, out));
  return out;
};
const slotNodes = (root, slot, id) => walk(root).filter((n) => n.dataset?.pluginSlot === slot && n.dataset?.plugin === id);
const framesIn = (el) => walk(el).filter((n) => n.tag === "iframe");
const frameText = async (el) => (await Promise.all(framesIn(el).map(frames.text))).join(" ");
const button = (root, slot, id, label) =>
  slotNodes(root, slot, id).flatMap((n) => walk(n)).find((n) => n.tag === "button" && n.textContent.includes(label));
const byClass = (root, cls) => walk(root).filter((n) => n.classList?.contains?.(cls));
const liveFrames = (id) => frames.frames().filter((f) => f.dataset.plugin === id);
// Waits until `fn()` is truthy, at most 3 s.
// Polls `fn` until it holds. Every caller expects it to, so a pass returns at
// its first true; the 30 s bound only fails a check that hangs. A count of
// 150 polls (3 s) was missed on a loaded machine, where a frame's worker
// thread answers late.
async function until(fn) {
  const deadline = Date.now() + 30_000;
  while (Date.now() < deadline) {
    if (await fn()) return true;
    await frames.settle(20);
  }
  return false;
}
const reported = (text) => until(() => reports.includes(text));

// ---- The cases ----------------------------------------------------------------

const host = await import("../ui/js/plugins.js");
host.pluginWait.ms = 3000;
const opened = [];
const toggled = [];
const drafts = [];
let userText = false;
host.setPluginHooks({
  openSession: async (id) => opened.push(id),
  activeSession: () => ({ id: "s9", cwd: "/work", title: "never sent", mode: "default" }),
  toggleColumn: (side) => toggled.push(side),
  composerSet: (text, from) => {
    if (userText) throw new Error("the composer holds the user's own text");
    drafts.push([text, from]);
  },
});
check("the page has no register: no plugin code runs in it", window.omnix?.plugins?.register, undefined);

// rightcol.js's panel() in small.
function panel(title) {
  const el = new El("div");
  el.className = "rightcol-panel";
  el.append(title);
  const inner = new El("div");
  inner.className = "panel-body";
  el.append(inner);
  return { el, body: inner };
}
const mounts = {};
let tabRedraws = 0;
for (const slot of ["sidebar", "pane", "header", "composer", "tab"]) {
  mounts[slot] = new El("div");
  body.appendChild(mounts[slot]);
  host.mountPluginSlot(slot, mounts[slot], slot === "pane" ? panel : undefined, slot === "tab" ? () => (tabRedraws += 1) : undefined);
}
const loaded = await host.loadPlugins();
await until(() => reports.includes("alpha: activate sidebar") && reports.includes("alpha: activate pane"));
check("loading answers no error", loaded.error, null);

// Every frame is sandboxed to scripts alone, under a CSP that opens no
// connection, and the page's register is nowhere.
{
  const all = framesIn(body);
  check("every plugin draws in frames", all.length > 0, true);
  check("each frame's sandbox is allow-scripts and nothing more", [...new Set(all.map((f) => f.getAttribute("sandbox")))], ["allow-scripts"]);
  const doc = all[0].srcdoc;
  check("its CSP comes before the runtime",
    doc.indexOf("Content-Security-Policy") >= 0 && doc.indexOf("Content-Security-Policy") < doc.indexOf("<script"), true);
  check("its CSP is the host's", doc.includes(`content="${host.FRAME_CSP}"`), true);
  check("the CSP allows no connection", /default-src 'none'/.test(host.FRAME_CSP) && !/connect-src/.test(host.FRAME_CSP), true);
  check("no frame names __TAURI__", doc.includes("__TAURI__"), false);
  check("the main frame is hidden", liveFrames("alpha").filter((f) => f.className.includes("plugin-frame-main")).map((f) => f.hidden), [true]);
  check("each frame carries its plugin", all.every((f) => typeof f.dataset.plugin === "string"), true);
  check("each frame follows the page's theme", await frames.theme(liveFrames("alpha")[0]), "dark");
}

// A `tab` is a node of its own in the `tab` mount, its
// title the strip's label, its frame filling the sidebar's body (a size it
// asks for is ignored), and it hears whether its tab is the one shown.
{
  const tab = slotNodes(mounts.tab, "tab", "alpha")[0];
  check("a tab is a section of its own in the tab mount", [tab?.tag, tab?.className, tab?.dataset.tabTitle], ["section", "plugin-tab", "Alpha tab"]);
  check("its frame draws its render", await until(async () => (await frameText(tab)) === "alpha tab"), true);
  const frame = framesIn(tab)[0];
  check("its frame is a tab frame in the tab's body",
    [frame?.className, frame?.parentNode?.className], ["plugin-frame plugin-frame-tab", "plugin-tab-body plugin-frame-host"]);
  check("activate runs in the tab frame, whose api.slot reads tab", await reported("alpha: activate tab"), true);
  check("a plugin with no tab draws no tab node", slotNodes(mounts.tab, "tab", "beta").length, 0);
  check("the core hears each redraw of the tab mount", tabRedraws > 0, true);
  const secret = /name="omnix-frame" content="([0-9a-f]+)"/.exec(frame.srcdoc)[1];
  frames.say(frame, { type: "size", height: 40, secret });
  check("a tab's frame takes no height it asks for: it fills the body", frame.style.height, undefined);
  check("a tab frame hears it is hidden while no tab of its is shown", await reported("alpha: tab visible false"), true);
  host.setPluginTab("alpha");
  check("and shown once the sidebar shows its tab", await reported("alpha: tab visible true"), true);
  host.setPluginTab("alpha");
  host.setPluginTab(null);
  check("and hidden again, once per change", await until(() => reports.filter((r) => r === "alpha: tab visible false").length === 2), true);
  await frames.settle(50);
  check("a choice that changes nothing says nothing", reports.filter((r) => r === "alpha: tab visible true").length, 1);
  check("any other frame reads visible once", await reported("alpha: pane visible true"), true);
}

// Every slot a plugin registers is drawn where the core mounted it.
{
  const side = slotNodes(mounts.sidebar, "sidebar", "alpha")[0];
  check("the section's title is the host's", byClass(side, "plugin-section-title")[0]?.textContent, "Alpha roster");
  check("the section draws in its frame", await frameText(side), "alpha roster");
  check("the pane draws in its frame", await frameText(slotNodes(mounts.pane, "pane", "alpha")[0]), "alpha pane");
  check("the pane's frame sits in the panel body", framesIn(slotNodes(mounts.pane, "pane", "alpha")[0])[0]?.parentNode?.className,
    "panel-body plugin-frame-host");
  check("header actions are buttons", ["Alpha head", "Alpha decide"].map((l) => !!button(mounts.header, "header", "alpha", l)), [true, true]);
  check("a composer action is a button", !!button(mounts.composer, "composer", "alpha", "Alpha compose"), true);
  check("hello draws its greeting in its section", await until(async () =>
    (await frameText(slotNodes(mounts.sidebar, "sidebar", "hello")[0])).includes("Hello, you")), true);
  check("activate runs in each frame it draws in, and the main frame",
    ["main", "sidebar", "pane"].every((s) => reports.includes(`alpha: activate ${s}`)), true);
  check("dispose never runs: it is retired", reports.some((r) => r.includes("dispose")), false);
}

// The failures: each says why on load, once, and draws nothing.
{
  const said = (re) => flashes.filter((f) => re.test(f)).length;
  check("a script that throws fails to load", said(/^Broken failed to load: broken on purpose$/), 1);
  check("a register as another plugin is refused", said(/^Impostor failed to load: it registered as alpha, not impostor$/), 1);
  check("a default export is not a register", said(/^Legacy failed to load: it never called window.omnix.plugins.register$/), 1);
  check("an activate past the bound is given up", said(/^Slow failed to load: its script did not finish within 3 s$/), 1);
  check("a bundle whose files did not arrive says so", said(/^Flaky failed to load: /), 1);
  for (const id of ["broken", "impostor", "legacy", "slow"]) {
    check(`${id} leaves no frame and no slot`, [liveFrames(id).length, slotNodes(body, "sidebar", id).length], [0, 0]);
  }
  check("the impostor drew nothing as alpha", (await frameText(mounts.sidebar)).includes("fake"), false);
  check("a second register is refused and the first stands", await reported("twice: second register: twice registered twice"), true);
  check("a register after the script settled is refused",
    await reported("twice: late register: window.omnix.plugins.register was called outside a plugin's load"), true);
  check("the first register draws", await frameText(slotNodes(mounts.sidebar, "sidebar", "twice")[0]), "first");
}

// A slot whose code throws costs that slot alone.
{
  check("a section that throws shows its failed row", await until(() =>
    slotNodes(mounts.sidebar, "sidebar", "clumsy")[0]?.textContent === "ClumsyThis section failed to draw: sidebar boom"), true);
  check("a pane whose title throws shows its failed row",
    slotNodes(mounts.pane, "pane", "clumsy")[0]?.textContent.includes("This pane failed to draw: title boom"), true);
  check("a null action draws no button, the next one does", slotNodes(mounts.header, "header", "clumsy")[0]?.textContent, "Clumsy act");
  check("an action list that is not an array draws nothing", slotNodes(mounts.composer, "composer", "clumsy").length, 0);
  const names = host.pluginSlashCommands().map((c) => c.name);
  check("slash entries that throw when read are left out", names.filter((n) => n.startsWith("clumsy")), ["clumsy-ok"]);
  await button(mounts.header, "header", "clumsy", "Clumsy act").click();
  check("an action that throws flashes its reason", await until(() => flashes.includes("Clumsy act: act boom")), true);
  const el = new El("div");
  el.className = "line plugin-line";
  body.appendChild(el);
  host.pluginRenderer("clumsy.x")({ a: 1 }, el);
  check("a renderer that throws falls back to the generic item", await until(() => el.children[0]?.textContent === "Clumsy: X"), true);
  check("its frame went with it", framesIn(el).length, 0);
  el.remove();
}

// Actions and commands run in the main frame, through the bridge.
{
  await button(mounts.header, "header", "alpha", "Alpha head").click();
  check("an action's request reaches its own route", await reported("alpha: header from alpha"), true);
  await button(mounts.header, "header", "alpha", "Alpha decide").click();
  check("a decide that the server refuses flashes its sentence", await until(() =>
    flashes.includes("Alpha decide: the alpha plugin neither created this session nor started a turn in it")), true);
  check("decide posts to the plugin's own decide route", decided.map((d) => [d.id, d.session, d.tool_call_id, d.allow]),
    [["alpha", "mine", "c1", true], ["alpha", "foreign", "c2", false]]);
  const alpha = host.pluginSlashCommands().find((c) => c.name === "alpha");
  check("a slash row names its plugin", [alpha?.plugin, alpha?.pluginName, alpha?.description], ["alpha", "Alpha", "Runs alpha"]);
  await alpha.run("some args");
  check("a slash command runs with its args", await reported("alpha: slash some args"), true);
}

// Items: a renderer draws in a frame of its own, and `on` reaches the
// frame that subscribed.
{
  const el = new El("div");
  el.className = "line plugin-line";
  body.appendChild(el);
  host.pluginRenderer("alpha.done")({ n: 1 }, el);
  check("an item draws in its own frame", el.dataset.pluginKind === "alpha.done" && framesIn(el).length === 1, true);
  check("its frame draws the renderer's text", await until(async () => (await frameText(el)) === "alpha done 1"), true);
  host.emitPluginItem("alpha.done", { n: 2 }, "s1");
  check("an item reaches the frame that subscribed", await reported("alpha: seen 2 in s1"), true);
  host.emitPluginItem("beta.other", { n: 3 }, "s1");
  await frames.settle(100);
  check("a kind no frame subscribed to reaches none", reports.some((r) => r.includes("seen 3")), false);
  globalThis.alphaItem = el;
}

// `send` reaches the plugin's own other frames and never another plugin's.
{
  await button(mounts.composer, "composer", "alpha", "Alpha compose").click();
  check("send reaches the plugin's other frames, with the sender's slot", await reported("alpha: sidebar heard 1 from main"), true);
  await frames.settle(100);
  check("send never reaches another plugin", reports.includes("beta: beta heard alpha"), false);
}

// The bridge keeps every call under the plugin's own routes.
{
  await button(mounts.header, "header", "probe", "Probe").click();
  const want = ["traversal", "encoded traversal", "dot segment", "backslash", "fragment", "newline", "not a string", "method",
    "asset traversal"].map((n) => `${n} refused`).concat("own ../x").join("; ");
  check("no request or asset leaves the plugin's own routes", await reported(`probe: ${want}`), true);
  check("no probe reached alpha's routes", fetched.filter((f) => f.includes("alpha/ping") && !f.includes("/plugins/alpha/ping")), []);
  check("ownPath keeps a query as it is", host.ownPath("/greet?name=../x"), "greet?name=../x");
  for (const bad of ["..", "a/../b", "%2E%2e/x", ".", "a\\b", "a#b", "a\u0000b", "%zz"]) {
    let refused = false;
    try {
      host.ownPath(bad);
    } catch {
      refused = true;
    }
    check(`ownPath refuses ${JSON.stringify(bad)}`, refused, true);
  }
  // A message from anything but a frame the host made, or from one of its
  // frames with another origin, is ignored: it gets no answer and reaches
  // no route.
  const before = fetched.length;
  const answers = [];
  const stranger = { postMessage: (m) => answers.push(m) };
  frames.deliver({ source: stranger, origin: "null", data: { type: "call", id: 1, method: "request", args: ["GET", "ping"] } });
  const own = liveFrames("alpha")[0];
  const secretOf = (frame) => /name="omnix-frame" content="([0-9a-f]+)"/.exec(frame.srcdoc)?.[1];
  frames.deliver({ source: own.contentWindow, origin: "http://127.0.0.1:1",
    data: { type: "call", id: 9, method: "request", args: ["GET", "ping"], secret: secretOf(own) } });
  await frames.settle(100);
  check("a stranger's or another origin's message reaches nothing", [answers.length, fetched.length - before], [0, 0]);
  check("a frame from another origin's message is not its own: the frame stays", own.contentWindow != null, true);
}

// The frame's secret: every frame has its own, written into its srcdoc
// and never into the bundle's reach, and a message without it, a second
// hello or a second load (a navigation) drops that frame.
{
  const all = framesIn(body);
  const secrets = all.map((f) => /name="omnix-frame" content="([0-9a-f]+)"/.exec(f.srcdoc)?.[1]);
  check("every frame has a secret of 128 bits", secrets.every((x) => /^[0-9a-f]{32}$/.test(x)), true);
  check("no two frames share one", new Set(secrets).size, secrets.length);
  const victim = framesIn(slotNodes(mounts.sidebar, "sidebar", "victim")[0])[0];
  check("the bundle cannot read its secret", await frames.evaluate(victim,
    "return document.querySelectorAll('meta').length + ' ' + document.querySelectorAll('script').length"), "0 0");
  const before = fetched.length;
  frames.say(victim, { type: "call", id: 1, method: "request", args: ["GET", "ping"] });
  await frames.settle(50);
  check("a message without the frame's secret drops the frame", [victim.contentWindow, fetched.length - before], [null, 0]);
  check("and its section says why", slotNodes(mounts.sidebar, "sidebar", "victim")[0]?.textContent,
    "VictimThis section failed to draw: it sent a message without its secret");
  const twice = framesIn(slotNodes(mounts.sidebar, "sidebar", "twice")[0])[0];
  const secret = /name="omnix-frame" content="([0-9a-f]+)"/.exec(twice.srcdoc)[1];
  frames.say(twice, { type: "hello", secret });
  await frames.settle(50);
  check("a second hello drops the frame", twice.contentWindow, null);
  check("and gets no second init", slotNodes(mounts.sidebar, "sidebar", "twice")[0]?.textContent,
    "TwiceThis section failed to draw: it said hello twice");
  const gamma = framesIn(slotNodes(mounts.sidebar, "sidebar", "gamma")[0])[0];
  gamma.dispatch("load");
  check("a frame that loads again (it navigated) is dropped", [gamma.contentWindow, slotNodes(mounts.sidebar, "sidebar", "gamma")[0]?.textContent],
    [null, "GammaThis section failed to draw: it left its page"]);
}

// The runtime's hash: one script, named by the frame's CSP and the page's.
{
  const hash = `sha256-${createHash("sha256").update(host.FRAME_RUNTIME_SCRIPT).digest("base64")}`;
  check("the runtime's hash is the script's", host.FRAME_RUNTIME_HASH, hash);
  check("each srcdoc carries exactly that script", framesIn(body).every((f) => f.srcdoc.includes(`<script type="module">${host.FRAME_RUNTIME_SCRIPT}</script>`)), true);
  check("the frame's CSP runs it by its hash, and no other inline script",
    host.FRAME_CSP.includes(`script-src '${hash}' blob:;`) && !/script-src[^;]*unsafe-inline/.test(host.FRAME_CSP), true);
  const conf = JSON.parse(readFileSync(new URL("../tauri.conf.json", import.meta.url), "utf8"));
  const csp = conf.app.security.csp;
  check("the page's CSP names it too", csp.includes(`'${hash}'`), true);
  check("the page runs no inline script and connects only to itself, the IPC and the local server",
    [/script-src 'self' blob: 'sha256-[^']+';/.test(csp), !/unsafe-inline[^;]*;[^;]*$/.test(csp.split("script-src")[1].split(";")[0]),
      /connect-src 'self' ipc: http:\/\/ipc\.localhost http:\/\/127\.0\.0\.1:\*;/.test(csp)], [true, true, true]);
  check("Tauri adds no nonce to style-src, which would void the frames' styles",
    conf.app.security.dangerousDisableAssetCspModification, ["style-src"]);
  check("every window refuses WebRTC past a proxy",
    conf.app.windows.every((w) => w.additionalBrowserArgs.includes("--force-webrtc-ip-handling-policy=disable_non_proxied_udp")), true);
}

// A frame's asked height is clamped: a section to the window.
{
  const alphaSide = framesIn(slotNodes(mounts.sidebar, "sidebar", "alpha")[0])[0];
  const secret = /name="omnix-frame" content="([0-9a-f]+)"/.exec(alphaSide.srcdoc)[1];
  frames.say(alphaSide, { type: "size", height: 999999, secret });
  check("a section is never taller than the window", alphaSide.style.height, "800px");
  frames.say(alphaSide, { type: "size", height: 40, secret });
  check("and takes what it asks under that", alphaSide.style.height, "40px");
}

// openSession opens only a session the plugin drives, by the server's own
// rule; activeSession reads the one on screen, and nothing else of its row.
{
  await button(mounts.header, "header", "alpha", "Alpha open").click();
  check("openSession opens a session the plugin drives", await reported("alpha: opened mine-1"), true);
  check("and one it does not is refused with the server's sentence", await until(() =>
    flashes.includes("Alpha open: the alpha plugin neither created this session nor started a turn in it")), true);
  check("so only the owned one opened", opened, ["mine-1"]);
  const asked = fetched.length;
  await button(mounts.header, "header", "alpha", "Alpha open bad").click();
  check("a malformed id is refused before any request", await until(() =>
    flashes.includes("Alpha open bad: a session id is a plain string")), true);
  check("and asks the server nothing", fetched.slice(asked).filter((f) => f.includes("owns")), []);
  await button(mounts.header, "header", "alpha", "Alpha active").click();
  check("activeSession is the id and cwd alone", await reported('alpha: active {"id":"s9","cwd":"/work"}'), true);
  host.emitPluginItem("active-session", { id: "s10", cwd: "/w2" }, "s10");
  check("a change of session reaches active-session", await reported('alpha: now on {"id":"s10","cwd":"/w2"}'), true);
}

// composer.set puts a draft in the composer and never sends it; it takes
// only a string within its bound, and never over the user's own text.
{
  await button(mounts.header, "header", "alpha", "Alpha draft").click();
  check("composer.set refuses anything but a bounded string",
    await reported("alpha: drafts a composer draft is a string | a composer draft is at most 20000 characters"), true);
  check("the draft reaches the composer with the plugin's name", drafts.slice(0, 2), [["a draft to send", "Alpha"], ["over the user's text", "Alpha"]]);
  userText = true;
  await button(mounts.header, "header", "alpha", "Alpha draft").click();
  check("never over the user's own text", await until(() => flashes.includes("Alpha draft: the composer holds the user's own text")), true);
  userText = false;
  check("and nothing was sent", fetched.filter((f) => f.includes("/turns") || f.includes("/steer")), []);
}

// Item runs: a plugin's items in a row share one frame; an item whose
// renderer fails ends the run, draws generic, and the next items start a
// new run; past the cap a "Show more" draws the rest into the same frame.
{
  const box = new El("div");
  body.appendChild(box);
  const line = (data) => {
    const el = new El("div");
    el.className = "line plugin-line";
    box.appendChild(el);
    host.pluginRenderer("alpha.done")(data, el);
    return el;
  };
  const els = [line({ n: 11 }), line({ n: 12 }), line({ n: 13 })];
  check("three items in a row share one frame", els.map((el) => framesIn(el).length), [1, 0, 0]);
  check("the others' lines are hidden", els.map((el) => el.hidden), [false, true, true]);
  check("the frame draws every item", await until(async () => (await frameText(els[0])) === "alpha done 11alpha done 12alpha done 13"), true);
  const core = new El("div");
  box.appendChild(core);
  const after = line({ n: 14 });
  check("an item after a core line starts a new run", framesIn(after).length, 1);

  const box2 = new El("div");
  body.appendChild(box2);
  const line2 = (data) => {
    const el = new El("div");
    el.className = "line plugin-line";
    box2.appendChild(el);
    host.pluginRenderer("alpha.done")(data, el);
    return el;
  };
  const mixed = [line2({ n: 21 }), line2({ n: "bad" }), line2({ n: 23 })];
  check("a failed item draws generic on its own line", await until(() => mixed[1].children[0]?.textContent === "Alpha: Done"), true);
  check("the items before it stay in the run", await frameText(mixed[0]), "alpha done 21");
  check("the items after it start a run of their own", await until(async () =>
    !mixed[2].hidden && (await frameText(mixed[2])) === "alpha done 23"), true);

  host.RUN_CAP.items = 2;
  const box3 = new El("div");
  body.appendChild(box3);
  const capped = [31, 32, 33].map((n) => {
    const el = new El("div");
    el.className = "line plugin-line";
    box3.appendChild(el);
    host.pluginRenderer("alpha.done")({ n }, el);
    return el;
  });
  const more = byClass(capped[0], "plugin-run-more")[0];
  check("past its cap a run offers Show more", more?.textContent, "Show 1 more");
  check("and draws only up to it", await until(async () => (await frameText(capped[0])) === "alpha done 31alpha done 32"), true);
  await more.click();
  check("Show more draws the rest into the same frame", await until(async () =>
    (await frameText(capped[0])) === "alpha done 31alpha done 32alpha done 33"), true);
  check("and goes once nothing waits", byClass(capped[0], "plugin-run-more").length, 0);
  host.RUN_CAP.items = 50;
}

// The run frames a plugin keeps live are capped across the transcript, so
// a renderer that fails on every other item, each failure ending its run,
// still costs the plugin at most the cap: past it the oldest run folds
// behind a Show button, which opens it again in place of the then oldest.
{
  host.RUN_CAP.frames = 3;
  const box = new El("div");
  body.appendChild(box);
  const lines = [];
  for (let i = 0; i < 10; i += 1) {
    const el = new El("div");
    el.className = "line plugin-line";
    box.appendChild(el);
    host.pluginRenderer("alpha.done")({ n: i % 2 ? "bad" : `ok${i}` }, el);
    lines.push(el);
  }
  const liveRunFrames = () => liveFrames("alpha").filter((f) => f.className.includes("plugin-frame-items"));
  check("every failing item ends its run, drawn generic", await until(() =>
    lines.filter((el, i) => i % 2 && el.children[0]?.textContent === "Alpha: Done").length === 5), true);
  await frames.settle(200);
  check("the plugin keeps no more run frames live than its cap", liveRunFrames().length <= 3, true);
  const folds = byClass(body, "plugin-run-show");
  check("the oldest runs fold behind a Show button", folds.length > 0 && folds.every((b) => /^Show \d+ items? from Alpha$/.test(b.textContent)), true);
  const reopened = folds.at(-1).parentNode;
  await folds.at(-1).click();
  check("Show opens a folded run again", await until(async () => framesIn(reopened).length === 1 && (await frameText(reopened)).startsWith("alpha done")), true);
  check("and the cap still holds", liveRunFrames().length <= 3, true);
  host.RUN_CAP.frames = 10;
}

// The chat slots: a fresh chat-empty and chat-end per session
// on screen, last in the transcript and never moved, chat-empty hidden at
// the first user item; columns.toggle takes the right column alone.
{
  const transcriptEl = new El("div");
  body.appendChild(transcriptEl);
  const first = new El("div");
  transcriptEl.appendChild(first);
  host.mountChatSlots(transcriptEl);
  const chatEl = transcriptEl.children.at(-1);
  check("the chat slots sit last in the transcript", chatEl.className, "plugin-chat");
  const [empty, end] = chatEl.children;
  check("chat-empty draws in its frame", await until(async () =>
    (await frameText(slotNodes(empty, "chat-empty", "alpha")[0] ?? new El("div"))) === "alpha says hi"), true);
  check("chat-end draws in its frame", await until(async () =>
    (await frameText(slotNodes(end, "chat-end", "alpha")[0] ?? new El("div"))) === "alpha at the end"), true);
  const line = host.transcriptAppend(transcriptEl, new El("div"));
  check("a new line goes before them, so they never move", transcriptEl.children.at(-1) === chatEl && transcriptEl.children.at(-2) === line, true);
  check("the transcript's last line is the line, not the slots", host.lastTranscriptLine(transcriptEl) === line, true);
  check("chat-empty shows while the session holds no message", empty.hidden, false);
  host.noteChatUser();
  check("and hides at its first", empty.hidden, true);
  const oldFrame = framesIn(end)[0];
  transcriptEl.replaceChildren();
  host.mountChatSlots(transcriptEl);
  check("another session draws them afresh", [oldFrame.contentWindow, transcriptEl.children[0].children[0].hidden], [null, false]);
  check("with new frames", await until(async () => (await frameText(transcriptEl.children[0])) === "alpha says hi alpha at the end"), true);
  await button(mounts.header, "header", "alpha", "Alpha column").click();
  check("columns.toggle takes the right column", await reported('alpha: left columns.toggle takes "right" alone'), true);
  check("through the core's own toggle", toggled, ["right"]);
  // A toggle needs the person's gesture, and runs at most once a second.
  await button(mounts.header, "header", "alpha", "Alpha column").click();
  check("a second toggle within the second is refused", await until(() =>
    flashes.includes("Alpha column: columns.toggle runs once a second")), true);
  await frames.settle(1100);
  const side = framesIn(slotNodes(mounts.sidebar, "sidebar", "alpha")[0])[0];
  await frames.evaluate(side, "toggleNow(); return 1");
  check("a frame with no click of the person's is refused", await reported("alpha: slot columns.toggle needs a click in the plugin"), true);
  await frames.gesture(side);
  await frames.evaluate(side, "toggleNow(); return 1");
  check("a click in the frame lets it toggle", await reported("alpha: slot toggled"), true);
  check("each toggle the core's own", toggled, ["right", "right"]);
}

// An item drawn off the page (a page held behind "Load
// earlier messages") opens no frame, which would never load there; its
// frame opens when its page joins. A frame its line took out of the page
// before it said hello is let go, so a transcript that drew and cleared
// items holds no record of them.
{
  const held = host.heldFrames();
  const off = new El("div");
  off.className = "line plugin-line";
  host.pluginRenderer("alpha.done")({ n: 41 }, off);
  check("an item drawn off the page holds no frame", [host.heldFrames(), off.dataset.pluginKind], [held, "alpha.done"]);
  body.appendChild(off);
  host.attachPluginItems();
  check("its frame opens when its page joins", await until(async () => (await frameText(off)) === "alpha done 41"), true);
  const before = host.heldFrames();
  const gone = new El("div");
  body.append(new El("div"), gone);
  host.pluginRenderer("alpha.done")({ n: 42 }, gone);
  gone.remove();
  check("an item drawn on the page holds a frame", host.heldFrames(), before + 1);
  host.frameBounds.unseenMs = 0;
  await frames.settle(5);
  host.emitPluginItem("alpha.other", {}, "s1");
  check("one taken out of the page is let go", host.heldFrames(), before);
  host.frameBounds.unseenMs = 10000;
}

// Settings: a panel draws in a frame in its card.
{
  const root = new El("div");
  body.appendChild(root);
  await host.renderPluginsSettings(root);
  const cards = byClass(root, "plugin-card");
  const alphaCard = cards.find((c) => c.textContent.includes("Alpha fills every slot."));
  check("a panel draws in a frame in its card", await until(async () =>
    (await frameText(byClass(alphaCard, "plugin-card-body")[0])) === "alpha settings"), true);
  const brokenCard = cards.find((c) => c.textContent.startsWith("Broken"));
  check("a failed plugin's card says why", byClass(brokenCard, "plugin-card-note")[0]?.textContent, "Broken failed to load: broken on purpose");
  globalThis.settingsRoot = root;
}

// A disable removes every frame of the plugin at once; an enable starts
// fresh ones; another plugin's node is never detached by the redraw.
{
  const root = globalThis.settingsRoot;
  const toggleOf = (name) =>
    byClass(root, "plugin-card").find((c) => c.textContent.startsWith(name)).children[0].children[1];
  const betaNode = slotNodes(mounts.sidebar, "sidebar", "beta")[0];
  const betaFrame = framesIn(betaNode)[0];
  const staleRow = host.pluginSlashCommands().find((c) => c.name === "alpha");
  const activates = reports.filter((r) => r === "alpha: activate main").length;
  const toggle = toggleOf("Alpha");
  toggle.checked = false;
  await toggle.dispatch("change");
  check("a disable leaves the plugin no frame", liveFrames("alpha").length, 0);
  check("and no slot", ["sidebar", "pane", "header", "composer", "tab"].map((s) => slotNodes(body, s, "alpha").length), [0, 0, 0, 0, 0]);
  check("nor a slash command", host.pluginSlashCommands().some((c) => c.plugin === "alpha"), false);
  check("its item draws the generic fallback", globalThis.alphaItem.children[0]?.textContent, "Alpha: Done");
  await staleRow.run("");
  check("a slash row listed before the disable runs nothing", flashes.at(-1), "Alpha is turned off");
  check("another plugin's node stays where it was", slotNodes(mounts.sidebar, "sidebar", "beta")[0] === betaNode, true);
  check("and its frame stays live", betaFrame.contentWindow != null, true);
  toggle.checked = true;
  await toggle.dispatch("change");
  check("an enable starts a fresh main frame", await until(() =>
    reports.filter((r) => r === "alpha: activate main").length === activates + 1), true);
  check("its slots draw again", await until(async () =>
    (await frameText(slotNodes(mounts.sidebar, "sidebar", "alpha")[0] ?? new El("div"))) === "alpha roster"), true);
  check("its item draws with its renderer again", await until(async () => (await frameText(globalThis.alphaItem)) === "alpha done 1"), true);
}

// A bundle whose files did not arrive is fetched again on the next load.
{
  down.delete("flaky");
  await host.loadPlugins();
  check("a bundle that failed to arrive loads on the next load", await until(async () =>
    (await frameText(slotNodes(mounts.sidebar, "sidebar", "flaky")[0] ?? new El("div"))) === "flaky up"), true);
}

// The sidebar's tab strip, Sessions and each plugin's tab,
// from the user's side. The sidebar mounts its own `sidebar` and `tab`
// slots, so this case runs last.
{
  El.prototype.focus ??= function () {
    globalThis.document.activeElement = this;
  };
  El.prototype.select ??= function () {};
  El.prototype.closest ??= function (sel) {
    for (let n = this; n && n.matches; n = n.parentNode) if (n.matches(sel)) return n;
    return null;
  };
  Object.defineProperty(El.prototype, "childNodes", { configurable: true, get() {
    return this.children;
  } });
  // The sidebar's icons are SVG markup, kept as text here.
  const clear = Object.getOwnPropertyDescriptor(El.prototype, "innerHTML").set;
  Object.defineProperty(El.prototype, "innerHTML", { configurable: true, set(html) {
    if (this.tag === "svg") this.markup = html;
    else clear.call(this, html);
  } });
  // A choice kept before plugin keys (`alpha`, not `plugin:alpha`) names
  // no tab, so the sidebar starts on Sessions.
  const store = new Map([["omnix:sidebar-tab", "alpha"]]);
  globalThis.localStorage = { getItem: (k) => store.get(k) ?? null, setItem: (k, v) => store.set(k, String(v)) };
  // The page's own nodes the sidebar asks for by id: `#shell` (pair.js and
  // the bridge collapse it on a phone) and Settings.
  const shell = new El("div");
  const settingsPage = Object.assign(new El("div"), { hidden: true });
  document.getElementById = (id) => ({ shell, "settings-page": settingsPage })[id] ?? null;
  body.appendChild(shell);
  const { Sidebar } = await import("../ui/js/sidebar.js");
  const { tabTitle } = await import("../ui/js/plugin-slots.js");
  check("a tab title is cut to 24 characters, and Sessions in any case is refused",
    [tabTitle("x".repeat(30)).length, tabTitle(" SESSIONS "), tabTitle(42), tabTitle("Bots")], [24, null, null, "Bots"]);
  check("a zero-width or full-width Sessions is refused too",
    [tabTitle("Sess\u200bions"), tabTitle("\uff53\uff45\uff53\uff53\uff49\uff4f\uff4e\uff53")], [null, null]);
  const aside = new El("aside");
  shell.appendChild(aside);
  const side = new Sidebar(aside, {});
  // No session rows: the fake DOM cannot match a row's own selectors, and
  // the strip is what this case reads.
  side.setRows([]);
  const strip = () => byClass(aside, "sidebar-tabs")[0];
  const tabs = () => byClass(strip() ?? new El("div"), "sidebar-tab");
  const shown = () => tabs().map((t) => [t.textContent, t.getAttribute("aria-selected"), t.getAttribute("tabindex")]);
  const picked = () => tabs().find((t) => t.getAttribute("aria-selected") === "true")?.dataset.tab;
  const panel = () => byClass(aside, "sidebar-sessions")[0];
  const tabSlot = () => byClass(aside, "plugin-slot-tab")[0];
  const footer = () => byClass(aside, "sidebar-footer-wrap")[0];
  const heard = (v) => reports.filter((r) => r === `alpha: tab visible ${v}`).length;
  check("the strip leads the sidebar while a plugin has a tab", [aside.children[0] === strip(), strip()?.hidden, strip()?.getAttribute("role")],
    [true, false, "tablist"]);
  check("Sessions first, then each plugin's tab in the list's order, Sessions chosen", shown(),
    [["Sessions", "true", "0"], ["Alpha tab", "false", "-1"], ["Seshy", "false", "-1"], ["A tab title far too long", "false", "-1"]]);
  check("a title reading Sessions gives way to the plugin's name, a long one is cut",
    tabs().slice(2).map((t) => t.textContent.length <= 24), [true, true]);
  check("each one a tab keyed sessions or plugin:<id>, with a DOM id of its own",
    tabs().map((t) => [t.getAttribute("role"), t.dataset.tab, t.id]),
    [["tab", "sessions", "sidebar-tab-sessions"], ["tab", "plugin:alpha", "sidebar-tab-plugin-alpha"],
      ["tab", "plugin:seshy", "sidebar-tab-plugin-seshy"], ["tab", "plugin:longy", "sidebar-tab-plugin-longy"]]);
  check("the Sessions body is one tabpanel labelled by its tab",
    [panel()?.getAttribute("role"), panel()?.getAttribute("aria-labelledby"), tabs()[0].getAttribute("aria-controls"),
      ["sidebar-search", "sidebar-top", "sidebar-projects", "plugin-slot-sidebar"].every((c) => panel().contains(byClass(aside, c)[0]))],
    ["tabpanel", "sidebar-tab-sessions", "sidebar-sessions", true]);
  check("on Sessions the body reads as before", [panel()?.hidden, tabSlot()?.hidden], [false, true]);
  check("a choice kept without its plugin key starts on Sessions", picked(), "sessions");
  const frame = framesIn(tabSlot())[0];
  const before = heard(true);
  const search = byClass(aside, "sidebar-search-input")[0];
  search.focus();
  await tabs()[1].click();
  check("a click chooses the plugin's tab", picked(), "plugin:alpha");
  check("whose frame stands in for the body, the footer staying",
    [panel().hidden, tabSlot().hidden, slotNodes(tabSlot(), "tab", "alpha")[0]?.hidden, footer()?.hidden], [true, false, false, false]);
  check("a focused part the choice hid hands focus to the chosen tab", document.activeElement === tabs()[1], true);
  check("the choice is kept for the next start", store.get("omnix:sidebar-tab"), "plugin:alpha");
  check("the tab's frame hears it is shown", await until(() => heard(true) === before + 1), true);
  side.render();
  check("a rebuild keeps the tab's frame in place and the choice", [framesIn(tabSlot())[0] === frame, frame.contentWindow != null, picked()],
    [true, true, "plugin:alpha"]);

  // The collapsed sidebar, the phone's overlay closed included, shows no tab.
  const hidOnce = heard(false);
  shell.classList.add("sidebar-collapsed");
  side.showTab();
  check("collapsed, the shown tab's frame hears it is hidden", await until(() => heard(false) === hidOnce + 1), true);
  shell.classList.remove("sidebar-collapsed");
  side.showTab();
  check("opened again, it hears it is shown", await until(() => heard(true) === before + 2), true);
  // A sidebar the layout hides (under 800 px with the right column open)
  // has no box: its tab's frame hears it is hidden too.
  aside.getClientRects = () => [];
  side.showTab();
  check("a sidebar with no box tells the tab it is hidden", await until(() => heard(false) === hidOnce + 2), true);
  delete aside.getClientRects;
  side.showTab();
  check("and drawn again, shown", await until(() => heard(true) === before + 3), true);

  // Ctrl+F is the sidebar's on every tab; it moves only on Sessions.
  let stopped = false;
  document.activeElement = tabs()[1];
  await aside.dispatch("keydown", { ctrlKey: true, key: "f", preventDefault: () => (stopped = true) });
  check("Ctrl+F on a plugin's tab is taken and leaves the hidden search alone", [stopped, document.activeElement === search], [true, false]);
  await strip().dispatch("keydown", { key: "ArrowLeft", target: tabs()[1] });
  check("Left on the strip moves to Sessions and chooses it", [picked(), document.activeElement === tabs()[0]], ["sessions", true]);
  await aside.dispatch("keydown", { ctrlKey: true, key: "f" });
  check("Ctrl+F on Sessions goes to the search", document.activeElement === search, true);
  await strip().dispatch("keydown", { key: "End", target: tabs()[0] });
  check("End moves to the last tab", picked(), "plugin:longy");

  // Ctrl+1..9, with the guards app.js's keys keep.
  const press = (e) => (docListeners.keydown ?? []).forEach((fn) => fn({ preventDefault() {}, altKey: false, shiftKey: false, ...e }));
  press({ ctrlKey: true, key: "1", code: "Digit1" });
  check("Ctrl+1 picks the first tab", picked(), "sessions");
  press({ ctrlKey: true, key: "9", code: "Digit9" });
  check("a digit past the strip's tabs picks nothing", picked(), "sessions");
  for (const [what, extra] of [["Shift", { shiftKey: true }], ["Alt", { altKey: true }], ["a handled key", { defaultPrevented: true }]]) {
    press({ ctrlKey: true, key: "2", code: "Digit2", ...extra });
    check(`Ctrl+2 with ${what} picks nothing`, picked(), "sessions");
  }
  settingsPage.hidden = false;
  press({ ctrlKey: true, key: "2", code: "Digit2" });
  check("Ctrl+2 under Settings picks nothing", picked(), "sessions");
  settingsPage.hidden = true;
  const { confirmOpenFolder } = await import("../ui/js/links.js");
  confirmOpenFolder("/somewhere", () => {});
  press({ ctrlKey: true, key: "2", code: "Digit2" });
  check("Ctrl+2 under a link's card picks nothing", picked(), "sessions");
  await walk(body).find((n) => n.tag === "button" && n.textContent === "Cancel").click();
  const terminal = new El("div");
  terminal.className = "term-screen";
  body.appendChild(terminal);
  terminal.focus();
  press({ ctrlKey: true, key: "2", code: "Digit2" });
  check("Ctrl+2 in a terminal is the terminal's", picked(), "sessions");
  terminal.remove();
  document.activeElement = body;
  press({ ctrlKey: true, key: "2", code: "Digit2" });
  check("Ctrl+2 picks the second", picked(), "plugin:alpha");

  // A store that throws keeps the choice for this window.
  globalThis.localStorage = { getItem() { throw new Error("no storage"); }, setItem() { throw new Error("no storage"); } };
  await tabs()[0].click();
  check("a store that throws on write leaves the choice made", picked(), "sessions");
  globalThis.localStorage = { getItem: (k) => store.get(k) ?? null, setItem: (k, v) => store.set(k, String(v)) };
  await tabs()[1].click();

  // On a phone an open a frame asks for closes the sidebar's overlay.
  html.classList.add("phone");
  await button(mounts.header, "header", "alpha", "Alpha open").click();
  check("on a phone, a plugin's openSession collapses the sidebar", await until(() => shell.classList.contains("sidebar-collapsed")), true);
  shell.classList.remove("sidebar-collapsed");
  side.showTab();

  const toggle = byClass(globalThis.settingsRoot, "plugin-card").find((c) => c.textContent.startsWith("Alpha")).children[0].children[1];
  toggle.checked = false;
  await toggle.dispatch("change");
  check("a plugin turned off takes its tab", tabs().map((t) => t.dataset.tab), ["sessions", "plugin:seshy", "plugin:longy"]);
  check("the sidebar falls back to Sessions", [picked(), panel().hidden, tabSlot().hidden], ["sessions", false, true]);
  check("and keeps the choice for when the plugin comes back", store.get("omnix:sidebar-tab"), "plugin:alpha");
  const atEnable = heard(true);
  toggle.checked = true;
  await toggle.dispatch("change");
  check("turned on again, its tab is the one shown", await until(() => picked() === "plugin:alpha" && tabSlot().hidden === false), true);
  check("and its fresh frame hears so", await until(() => heard(true) === atEnable + 1), true);
  const fresh = framesIn(slotNodes(tabSlot(), "tab", "alpha")[0])[0];
  check("a frame made on a phone carries html.phone for the bundle's rules",
    await frames.evaluate(fresh, "return document.documentElement.classList.contains('phone')"), "true");
  html.classList.remove("phone");

  // A store that throws on read starts on Sessions.
  globalThis.localStorage = { getItem() { throw new Error("no storage"); }, setItem() {} };
  const other = new Sidebar(shell.appendChild(new El("aside")), {});
  check("a store that throws on read starts on Sessions", other.tabChoice, "sessions");
}

check("no plugin error escapes as an unhandled rejection", unhandled, []);
frames.close();
if (failures) {
  console.log(`${failures} failed`);
  process.exit(1);
}
process.exit(0);

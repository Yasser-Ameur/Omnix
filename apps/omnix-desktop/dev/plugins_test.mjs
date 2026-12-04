// A plugin log item draws with the plugin's own renderer, else
// the generic fallback, which shows labels and readable values and never
// raw JSON. Run with `node dev/plugins_test.mjs` from apps/omnix-desktop.

import { El } from "./fake_dom.mjs";

// Dev mode, so api.js reaches the server through the fake `fetch` below.
globalThis.location = { search: "?port=1&token=t" };
globalThis.window = {};
globalThis.document = { createElement: (tag) => new El(tag), querySelector: () => null };
globalThis.CSS = { escape: (s) => s };
console.error = () => {};

const { drawItem, pluginRenderer, pluginWait, renderPluginsSettings, RESERVED } = await import("../ui/js/plugins.js");

let failures = 0;
function check(name, actual, expected) {
  const a = JSON.stringify(actual);
  const e = JSON.stringify(expected);
  if (a !== e) {
    failures += 1;
    console.log(`FAIL ${name}: got ${a}, want ${e}`);
  } else {
    console.log(`ok   ${name}`);
  }
}

const row = { id: "hello", name: "Hello" };
const pairs = (el) => {
  const list = el.children.find((c) => c.tag === "dl");
  return list ? list.children.map((c) => `${c.tag}:${c.textContent}`) : null;
};

// No renderer: the head, then each field as a dt and a dd.
{
  const el = new El("div");
  drawItem(row, null, "hello.echoed", { text: "ping", seen_by: ["a", "b"], meta: { at_ms: 3 }, none: null }, el);
  check("generic head", el.children[0].textContent, "Hello: Echoed");
  check("generic fields", pairs(el), [
    "dt:Text", "dd:ping",
    "dt:Seen by", "dd:a, b",
    "dt:Meta", "dd:At ms 3",
    "dt:None", "dd:none",
  ]);
  check("never raw JSON", /[{}"]/.test(el.textContent), false);
}

// A scalar payload reads as its value.
{
  const el = new El("div");
  drawItem(row, null, "hello.echoed", "just text", el);
  check("scalar payload", el.children.map((c) => c.textContent), ["Hello: Echoed", "just text"]);
}

// The plugin's own renderer draws when it works.
{
  const el = new El("div");
  drawItem(row, (data, target) => (target.textContent = `own ${data.text}`), "hello.echoed", { text: "ping" }, el);
  check("own renderer", el.textContent, "own ping");
}

// A renderer that throws after drawing half an item falls back cleanly.
{
  const el = new El("div");
  const broken = (data, target) => {
    target.appendChild(new El("span")).textContent = "half";
    throw new Error("boom");
  };
  drawItem(row, broken, "hello.echoed", { text: "ping" }, el);
  check("throwing renderer falls back", el.children[0].textContent, "Hello: Echoed");
  check("nothing of the half drawn item stays", el.textContent.includes("half"), false);
}

// An item of a plugin the list does not know (the list failed, or the
// build lacks it) still draws, under its id; a core kind never does.
{
  const el = new El("div");
  pluginRenderer("bots.routine_ran")({ name: "daily" }, el);
  check("unknown plugin kind head", el.children[0].textContent, "bots: Routine ran");
  check("unknown plugin kind fields", pairs(el), ["dt:Name", "dd:daily"]);
  for (const core of ["tool.result", "turn.done", "usage", "Bots.x", "bots."]) {
    check(`no fallback for ${core}`, pluginRenderer(core), null);
  }
}

// The page's reserved words are the crate's own, word for word, so a core
// kind never draws as a plugin item and a plugin's never goes undrawn.
{
  const { readFileSync } = await import("node:fs");
  const src = readFileSync(new URL("../../../crates/omnix/src/plugin.rs", import.meta.url), "utf8");
  const list = src.slice(src.indexOf("pub const RESERVED_IDS"));
  const words = [...list.slice(0, list.indexOf("];")).matchAll(/^\s*"([a-z-]+)",/gm)].map((m) => m[1]);
  check("reserved words match the crate", RESERVED, words);
  check("a dashed reserved head is core", pluginRenderer("browser-take.x"), null);
}

// A toggle the server refuses flips back with the server's reason under
// its card, and a toggle that succeeds clears it.
{
  let disableFails = true;
  const reply = (status, body) => ({ ok: status < 400, status, text: async () => JSON.stringify(body) });
  globalThis.fetch = async (url, opts) => {
    const path = new URL(url).pathname;
    if (path === "/plugins") return reply(200, [{ id: "hello", name: "Hello", enabled: true, log_kinds: [], ui: null }]);
    if (path === "/plugins/hello/settings") return reply(200, {});
    if (path === "/plugins/hello/disable" && opts?.method === "POST") {
      return disableFails
        ? reply(500, { error: "could not save the plugin state: disk full" })
        : reply(200, { id: "hello", enabled: false });
    }
    return reply(404, { error: "not found" });
  };
  const find = (el, cls) => {
    if (String(el.className ?? "").split(" ").includes(cls)) return el;
    for (const child of el.children ?? []) {
      const hit = find(child, cls);
      if (hit) return hit;
    }
    return null;
  };
  const root = new El("div");
  await renderPluginsSettings(root);
  const flip = async () => {
    const toggle = find(root, "plugin-card-toggle");
    toggle.checked = false;
    await toggle.dispatch("change");
  };
  await flip();
  check("failed toggle keeps its reason", find(root, "plugin-card-note").textContent, "could not save the plugin state: disk full");
  check("failed toggle flips back", find(root, "plugin-card-toggle").checked, true);
  disableFails = false;
  await flip();
  check("a toggle that succeeds clears the reason", find(root, "plugin-card-note").textContent, "");
}

// A toggle changes only its own card: an unsaved edit in another card and
// the focused switch itself survive it.
{
  const reply = (status, body) => ({ ok: status < 400, status, text: async () => JSON.stringify(body) });
  const rows = [
    { id: "one", name: "One", enabled: true, log_kinds: [], ui: null },
    { id: "two", name: "Two", enabled: true, log_kinds: [], ui: null },
  ];
  globalThis.fetch = async (url, opts) => {
    const path = new URL(url).pathname;
    if (path === "/plugins") return reply(200, rows);
    if (path === "/plugins/two/disable" && opts?.method === "POST") {
      rows[1] = { ...rows[1], enabled: false };
      return reply(200, { id: "two", enabled: false });
    }
    if (path.endsWith("/settings")) return reply(200, { greeting: "Hi" });
    return reply(404, { error: "not found" });
  };
  const findAll = (el, cls, out = []) => {
    if (String(el.className ?? "").split(" ").includes(cls)) out.push(el);
    for (const child of el.children ?? []) findAll(child, cls, out);
    return out;
  };
  const root = new El("div");
  await renderPluginsSettings(root);
  const [formOne] = findAll(root, "plugin-settings-form");
  const input = formOne.children[0].children[1];
  input.value = "Unsaved";
  const toggleTwo = findAll(root, "plugin-card-toggle")[1];
  globalThis.document.activeElement = toggleTwo;
  toggleTwo.checked = false;
  await toggleTwo.dispatch("change");
  check("the other card's edit survives", findAll(root, "plugin-settings-form")[0].children[0].children[1].value, "Unsaved");
  check("the toggled switch is still in the list", findAll(root, "plugin-card-toggle")[1] === toggleTwo, true);
  check("focus stays on the toggled switch", globalThis.document.activeElement === toggleTwo, true);
  check("the switch shows the answer", toggleTwo.checked, false);
  check("the disabled card's form is gone", findAll(root, "plugin-settings-form").length, 1);
  delete globalThis.document.activeElement;
}

// A plugin with no panel gets the generic form: a boolean draws as the
// settings pane's switch, and a save posts only the keys it changed.
{
  const posts = [];
  const reply = (status, body) => ({ ok: status < 400, status, text: async () => JSON.stringify(body) });
  globalThis.fetch = async (url, opts) => {
    const path = new URL(url).pathname;
    if (path === "/plugins") return reply(200, [{ id: "gen", name: "Gen", enabled: true, log_kinds: [], ui: null }]);
    if (path === "/plugins/gen/settings" && opts?.method === "POST") {
      posts.push(JSON.parse(opts.body));
      return reply(200, {});
    }
    if (path === "/plugins/gen/settings") return reply(200, { greeting: "Hi", loud: false, list: [1] });
    return reply(404, { error: "not found" });
  };
  const find = (el, cls) => {
    if (String(el.className ?? "").split(" ").includes(cls)) return el;
    for (const child of el.children ?? []) {
      const hit = find(child, cls);
      if (hit) return hit;
    }
    return null;
  };
  const root = new El("div");
  await renderPluginsSettings(root);
  const form = find(root, "plugin-settings-form");
  const loud = find(form, "settings-switch");
  check("a boolean setting is the settings switch", loud?.type, "checkbox");
  check("its label lays out as a row", find(form, "plugin-settings-switch") !== null, true);
  loud.checked = true;
  await form.dispatch("submit");
  check("a save posts only the edited key", posts, [{ loud: true }]);
  await form.dispatch("submit");
  check("a save with nothing edited posts nothing", posts.length, 1);
}

// A bundle that never settles holds up neither the list nor the bundle
// after it: loading gives up on it and notes why on its card.
{
  pluginWait.ms = 50;
  const head = new El("head");
  globalThis.document.head = head;
  const reply = (status, body) => ({ ok: status < 400, status, text: async () => JSON.stringify(body) });
  globalThis.fetch = async (url) => {
    const path = new URL(url).pathname;
    if (path === "/plugins") {
      return reply(200, [
        { id: "stuck", name: "Stuck", enabled: true, log_kinds: [], ui: { id: "stuck", style: "a.css" } },
        { id: "fine", name: "Fine", enabled: true, log_kinds: [], ui: { id: "fine", style: "a.css" } },
      ]);
    }
    if (path === "/plugins/stuck/ui/a.css") return new Promise(() => {});
    if (path === "/plugins/fine/ui/a.css") {
      const bytes = new TextEncoder().encode(".fine {}");
      return { ok: true, status: 200, headers: { get: () => "text/css" }, arrayBuffer: async () => bytes.buffer };
    }
    if (path.endsWith("/settings")) return reply(200, {});
    return reply(404, { error: "not found" });
  };
  const root = new El("div");
  const started = Date.now();
  await renderPluginsSettings(root);
  check("a stuck bundle is given up on", Date.now() - started < 2000, true);
  // A bundle's style goes into its own frames,
  // never into the page.
  check("no plugin style enters the page", head.children.length, 0);
  const notes = [];
  const walk = (el) => {
    if (String(el.className ?? "").split(" ").includes("plugin-card-note")) notes.push(el.textContent);
    (el.children ?? []).forEach(walk);
  };
  walk(root);
  check("its card says why", notes[0], "Stuck failed to load: its interface did not finish within 0.05 s");
  check("the bundle after it still loads", notes[1], "");
}

if (failures) {
  console.log(`${failures} failed`);
  process.exit(1);
}

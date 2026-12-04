// The fake document, frame clock and inputs that
// dev/diff_test.mjs and dev/perf_ui.mjs share. `frame()` runs the
// animation frame callbacks queued so far (and answers 1, one frame);
// `created` counts elements made, `maxQueued` the most callbacks ever
// waiting on one frame.

import { El } from "./fake_dom.mjs";

// One compound selector (`tag.a.b[x="y"]`) against one element.
function compound(el, sel) {
  const m = /^([a-z0-9]*)((?:\.[\w-]+)*)((?:\[[\w-]+(?:=["'][^"']*["'])?\])*)$/i.exec(sel);
  if (!m) throw new Error(`the fake DOM cannot match ${sel}`);
  const [, tag, classes, attrs] = m;
  if (tag && el.tag !== tag.toLowerCase()) return false;
  for (const c of classes.split(".").filter(Boolean)) if (!el.classList?.contains(c)) return false;
  for (const [, name, value] of attrs.matchAll(/\[([\w-]+)(?:=["']([^"']*)["'])?\]/g)) {
    const have = el.getAttribute?.(name);
    if (have == null || (value !== undefined && have !== value)) return false;
  }
  return true;
}

export class Node extends El {
  set innerHTML(html) {
    if (html === "") this.replaceChildren();
    else this.raw = html;
  }
  get innerHTML() {
    return this.raw ?? "";
  }
  // Comma lists, descendant and `:scope >` child steps over compound
  // selectors: what the sidebar and the right column ask.
  querySelectorAll(selector) {
    const out = new Set();
    for (const one of selector.split(",").map((s) => s.trim())) {
      const steps = one.split(/\s+/);
      let scope = [this];
      let child = false;
      for (const step of steps) {
        if (step === ":scope") continue;
        if (step === ">") {
          child = true;
          continue;
        }
        const next = [];
        for (const root of scope) {
          const walk = (el) => el.children.forEach((c) => {
            if (c.tag !== "#text" && compound(c, step)) next.push(c);
            if (!child && c.children) walk(c);
          });
          walk(root);
        }
        scope = [...new Set(next)];
        child = false;
      }
      for (const el of scope) if (el !== this) out.add(el);
    }
    return [...out];
  }
  matches(selector) {
    return selector.split(",").some((s) => compound(this, s.trim()));
  }
  after(...els) {
    const parent = this.parentNode;
    if (!parent) return;
    let next = parent.nodes[parent.nodes.indexOf(this) + 1];
    for (const el of els) {
      if (next) parent.insertBefore(el, next);
      else parent.appendChild(el);
    }
  }
  get childNodes() {
    return this.nodes;
  }
  hasChildNodes() {
    return this.nodes.length > 0;
  }
  replaceWith(...kids) {
    const parent = this.parentNode;
    if (!parent) return;
    for (const kid of kids) parent.insertBefore(kid, this);
    parent.removeChild(this);
  }
  focus() {}
  replaceChild(fresh, old) {
    this.insertBefore(fresh, old);
    this.removeChild(old);
    return old;
  }
  before(el) {
    this.parentNode?.insertBefore(el, this);
  }
  closest() {
    return null;
  }
  getBoundingClientRect() {
    return { left: 0, top: 0, width: 0, height: 0, bottom: 0 };
  }
  get previousElementSibling() {
    const kids = this.parentNode?.children ?? [];
    return kids[kids.indexOf(this) - 1] ?? null;
  }
  get nextElementSibling() {
    const kids = this.parentNode?.children ?? [];
    return kids[kids.indexOf(this) + 1] ?? null;
  }
  get isConnected() {
    let el = this;
    while (el.parentNode) el = el.parentNode;
    return el === globalThis.document?.body;
  }
}

export function streamDom() {
  const saved = {};
  for (const k of ["document", "window", "location", "requestAnimationFrame", "cancelAnimationFrame", "navigator", "localStorage", "performance"]) {
    saved[k] = Object.getOwnPropertyDescriptor(globalThis, k);
  }
  const state = {
    created: 0,
    queue: [],
    maxQueued: 0,
    frames: 0,
    clock: 0,
    // Page milliseconds each element made costs, to stand in for a slow
    // render.
    costPerElement: 0,
  };
  const body = new Node("body");
  const make = (tag) => {
    state.created += 1;
    state.clock += state.costPerElement;
    return new Node(tag);
  };
  const set = (k, v) => Object.defineProperty(globalThis, k, { value: v, configurable: true, writable: true });
  const docListeners = [];
  set("document", {
    body,
    hidden: false,
    activeElement: body,
    createElement: make,
    createElementNS: (_, tag) => make(tag),
    createDocumentFragment: () => make("#fragment"),
    createTextNode: (text) => Object.assign(new Node("#text"), { ownText: String(text) }),
    addEventListener: (type, fn) => docListeners.push([type, fn]),
    removeEventListener() {},
    dispatchEvent: () => true,
    querySelector: () => null,
    querySelectorAll: () => [],
    getElementById: () => null,
  });
  set("window", { addEventListener() {}, removeEventListener() {} });
  set("location", { search: "" });
  set("navigator", { clipboard: null });
  set("localStorage", { getItem: () => null, setItem() {}, removeItem() {} });
  set("requestAnimationFrame", (fn) => {
    state.queue.push(fn);
    state.maxQueued = Math.max(state.maxQueued, state.queue.length);
    return state.queue.length;
  });
  set("cancelAnimationFrame", () => {});
  // The page clock moves only with frames, 17 ms each, so a render costs
  // nothing on it and every frame may flush.
  set("performance", { now: () => state.clock });
  return {
    state,
    body,
    get created() {
      return state.created;
    },
    get maxQueued() {
      return state.maxQueued;
    },
    // Hides or shows the page and fires `visibilitychange`.
    setHidden(hidden) {
      globalThis.document.hidden = hidden;
      for (const [type, fn] of docListeners) if (type === "visibilitychange") fn({ type });
    },
    frame() {
      state.clock += 17;
      const run = state.queue;
      state.queue = [];
      for (const fn of run) fn(0);
      state.frames += 1;
      return 1;
    },
    transcript(Transcript) {
      const container = make("div");
      Object.assign(container, { scrollTop: 0, scrollHeight: 0, clientHeight: 0 });
      body.appendChild(container);
      return new Transcript(container);
    },
    ser(el) {
      const walk = (n) => [n.tag, n.className, n.raw ?? null, n.ownText, n.childNodes.map(walk)];
      return walk(el);
    },
    restore() {
      for (const [k, d] of Object.entries(saved)) {
        if (d) Object.defineProperty(globalThis, k, d);
        else delete globalThis[k];
      }
    },
  };
}

// A markdown reply of about `size` characters: headings, prose with inline
// marks, lists, a table, a quote, closed fences, and an open fence at the
// end, the case a finished reply must still highlight.
export function markdownReply(size) {
  const section = (n) => [
    `## Section ${n}`,
    "",
    `Some **bold** prose with \`code ${n}\` and a [link](https://example.com/${n}) that runs on`,
    "over two lines of the same paragraph.",
    "",
    "- first item",
    "- second item with _emphasis_",
    "",
    "1. one",
    "2. two",
    "",
    "```js",
    `const x${n} = "a string"; // a comment`,
    "function f() { return null; }",
    "```",
    "",
    "| a | b |",
    "|---|---|",
    `| ${n} | two |`,
    "",
    "> a quote",
    "",
    "---",
    "",
  ].join("\n");
  let out = "";
  for (let n = 0; out.length < size; n += 1) out += section(n);
  return `${out}\`\`\`rust\nfn open() { let s = "unclosed"; }\n`;
}

// The right column's input: the active session `a`, three running agents
// under it, twenty finished ones, and forty unrelated idle sessions, the
// rows a firehose `session.changed` keeps sending.
export function rightcolRows(stamp = 0) {
  const t = "2026-10-03T10:00:00Z";
  return [
    { id: "a", kind: "session", title: "active", running: true },
    ...Array.from({ length: 3 }, (_, i) => ({ id: `run${i}`, kind: "agent", parent: "a", title: `agent ${i}`, state: "running", started_at: t, tool_calls: 2 })),
    ...Array.from({ length: 20 }, (_, i) => ({ id: `done${i}`, kind: "agent", parent: "a", title: `done ${i}`, state: "done", started_at: t, ended_at: t })),
    ...Array.from({ length: 40 }, (_, i) => ({ id: `other${i}`, kind: "session", title: `other ${i} ${stamp}`, state: "idle" })),
  ];
}

// A RightColumn's card state without its panes, the timers counted.
export function cardColumn(RightColumn) {
  const col = Object.create(RightColumn.prototype);
  const make = (tag) => globalThis.document.createElement(tag);
  Object.assign(col, {
    cb: {},
    rows: [],
    transcriptGroups: [],
    clearedIds: new Set(),
    aborting: new Set(),
    doneVisible: false,
    tickHandles: [],
    bgListEl: make("div"),
    bgDoneEl: make("button"),
    bgDoneListEl: make("div"),
  });
  const timers = new Set();
  const saved = [globalThis.setInterval, globalThis.clearInterval];
  globalThis.setInterval = () => {
    const id = Symbol("interval");
    timers.add(id);
    return id;
  };
  globalThis.clearInterval = (id) => timers.delete(id);
  return { col, timers, restore: () => ([globalThis.setInterval, globalThis.clearInterval] = saved) };
}

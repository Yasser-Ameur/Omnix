// The fake DOM the plugin tests share (dev/plugins_test.mjs and
// dev/plugin_slots_test.mjs): the smallest the plugin host touches. A
// test may extend it, never weaken an assertion that leans on it.

const camel = (name) => name.replace(/-([a-z])/g, (_, c) => c.toUpperCase());

// A test that needs a MutationObserver installs this one: every child list
// change under an observed root is a record, delivered in a microtask as a
// browser does. More than 100 deliveries with no task between them means a
// draw is waking itself: it throws (the count starts over at each task).
const observers = new Set();
function mutated(target, added, removed) {
  for (const o of observers) {
    if (o.root?.contains(target)) {
      o.records.push({ target, addedNodes: added, removedNodes: removed });
      o.schedule();
    }
  }
}
export class FakeMutationObserver {
  constructor(callback) {
    this.callback = callback;
    this.records = [];
    this.deliveries = 0;
    this.pending = false;
  }
  observe(root) {
    this.root = root;
    observers.add(this);
  }
  disconnect() {
    observers.delete(this);
  }
  schedule() {
    if (this.pending) return;
    this.pending = true;
    queueMicrotask(() => {
      this.pending = false;
      const records = this.records.splice(0);
      if (!records.length) return;
      this.deliveries += 1;
      if (this.deliveries === 1) setTimeout(() => (this.deliveries = 0), 0);
      if (this.deliveries > 100) throw new Error("a MutationObserver keeps waking itself");
      this.callback(records, this);
    });
  }
}

export class El {
  constructor(tag) {
    this.tag = tag.toLowerCase();
    this.tagName = tag.toUpperCase();
    this.nodes = [];
    this.parentNode = null;
    this.className = "";
    this.ownText = "";
    this.attrs = {};
    this.dataset = {};
    this.style = {};
    this.listeners = {};
    this.hidden = false;
    const self = this;
    this.classList = {
      add: (...cs) => cs.forEach((c) => !self.classList.contains(c) && (self.className = `${self.className} ${c}`.trim())),
      remove: (...cs) => (self.className = self.className.split(" ").filter((x) => !cs.includes(x)).join(" ")),
      contains: (c) => self.className.split(" ").includes(c),
      toggle: (c, on) => ((on ?? !self.classList.contains(c)) ? self.classList.add(c) : self.classList.remove(c)),
    };
  }
  setAttribute(name, value) {
    this.attrs[name] = String(value);
    if (name.startsWith("data-")) this.dataset[camel(name.slice(5))] = String(value);
    if (name === "class") this.className = String(value);
  }
  getAttribute(name) {
    if (name.startsWith("data-")) return this.dataset[camel(name.slice(5))] ?? null;
    return this.attrs[name] ?? null;
  }
  removeAttribute(name) {
    delete this.attrs[name];
    if (name.startsWith("data-")) delete this.dataset[camel(name.slice(5))];
  }
  addEventListener(type, listener) {
    (this.listeners[type] ??= []).push(listener);
  }
  removeEventListener(type, listener) {
    this.listeners[type] = (this.listeners[type] ?? []).filter((l) => l !== listener);
  }
  // Fires the listeners and answers what they returned, so a case can
  // await an async handler.
  dispatch(type, event = {}) {
    const e = { type, target: this, currentTarget: this, preventDefault() {}, stopPropagation() {}, ...event };
    const out = (this.listeners[type] ?? []).map((l) => l(e));
    if (typeof this[`on${type}`] === "function") out.push(this[`on${type}`](e));
    return Promise.allSettled(out);
  }
  click() {
    return this.dispatch("click");
  }
  adopt(kids) {
    for (const kid of kids) {
      if (kid?.parentNode) kid.parentNode.nodes = kid.parentNode.nodes.filter((c) => c !== kid);
      if (kid && typeof kid === "object") kid.parentNode = this;
    }
    // A string is a text node of its own, its parent set as a browser's.
    return kids.map((k) => (typeof k === "string" ? Object.assign(new El("#text"), { ownText: k, parentNode: this }) : k));
  }
  appendChild(child) {
    const added = this.adopt([child]);
    this.nodes.push(...added);
    mutated(this, added, []);
    return child;
  }
  append(...kids) {
    const added = this.adopt(kids);
    this.nodes.push(...added);
    if (added.length) mutated(this, added, []);
  }
  prepend(...kids) {
    const added = this.adopt(kids);
    this.nodes.unshift(...added);
    if (added.length) mutated(this, added, []);
  }
  insertBefore(child, ref) {
    const [kid] = this.adopt([child]);
    const at = this.nodes.indexOf(ref);
    this.nodes.splice(at < 0 ? this.nodes.length : at, 0, kid);
    mutated(this, [kid], []);
    return child;
  }
  removeChild(child) {
    this.nodes = this.nodes.filter((c) => c !== child);
    child.parentNode = null;
    mutated(this, [], [child]);
    return child;
  }
  closest(sel) {
    for (let el = this; el; el = el.parentNode) if (el.matches?.(sel)) return el;
    return null;
  }
  remove() {
    this.parentNode?.removeChild(this);
  }
  // As in a browser, removing the focused element drops focus to <body>.
  replaceChildren(...kids) {
    const focused = globalThis.document?.activeElement;
    if (focused && this.nodes.some((c) => !kids.includes(c) && c.contains?.(focused))) {
      globalThis.document.activeElement = globalThis.document.body ?? "body";
    }
    const removed = this.nodes;
    for (const c of removed) c.parentNode = null;
    this.nodes = [];
    this.ownText = "";
    if (removed.length) mutated(this, [], removed);
    this.append(...kids);
  }
  contains(other) {
    return other === this || this.nodes.some((c) => c.contains?.(other));
  }
  get firstChild() {
    return this.nodes[0] ?? null;
  }
  // Elements only, as in a browser; `childNodes` holds the text too.
  get children() {
    return this.nodes.filter((c) => c.tag !== "#text");
  }
  get lastElementChild() {
    return this.children.at(-1) ?? null;
  }
  set innerHTML(html) {
    if (html !== "") throw new Error("the fake DOM only clears innerHTML");
    this.replaceChildren();
  }
  // Text is a node of its own (`#text`), as in a browser: setting it
  // leaves one child, none for an empty text.
  set textContent(text) {
    if (this.tag === "#text") {
      this.ownText = String(text);
      return;
    }
    const value = String(text);
    if (value === "") this.replaceChildren();
    else this.replaceChildren(value);
  }
  get childNodes() {
    return this.nodes;
  }
  get textContent() {
    return this.ownText + this.nodes.map((c) => c.textContent).join("");
  }
  // `tag`, `.class` and `[data-x="y"]`, alone or joined, and nothing else.
  matches(sel) {
    const m = /^([a-z0-9]*)(?:\.([\w-]+))?(?:\[data-([\w-]+)="([^"]*)"\])?$/i.exec(sel);
    if (!m) throw new Error(`the fake DOM cannot match ${sel}`);
    const [, tag, cls, data, value] = m;
    return (!tag || this.tag === tag.toLowerCase())
      && (!cls || this.classList.contains(cls))
      && (!data || this.dataset[camel(data)] === value);
  }
  querySelectorAll(sel) {
    const out = [];
    // Elements only: a text node matches no selector.
    const walk = (el) => el.children.forEach((c) => (c.matches?.(sel) && out.push(c), walk(c)));
    walk(this);
    return out;
  }
  querySelector(sel) {
    return this.querySelectorAll(sel)[0] ?? null;
  }
}

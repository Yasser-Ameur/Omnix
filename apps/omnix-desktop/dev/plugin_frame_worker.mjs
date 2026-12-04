// One plugin frame for the node tests (dev/plugin_frames.mjs): a worker
// thread is a realm of its own that reaches its parent only by messages,
// as a sandboxed iframe does. It gives the frame runtime
// (ui/js/plugin-frame.js) the fake DOM and runs it, so a bundle imports
// and draws here exactly as in the app. A message carrying `__test` is the
// harness's own (read the frame's text, click a node) and never reaches
// the runtime.

import { parentPort, workerData } from "node:worker_threads";
import { El } from "./fake_dom.mjs";
import { frameRuntime } from "../ui/js/plugin-frame.js";

const html = new El("html");
const head = new El("head");
const body = new El("body");
html.append(head, body);
// What the srcdoc carries ahead of the runtime: its secret's meta and its
// script, which the runtime removes before the bundle loads.
const meta = new El("meta");
meta.setAttribute("name", "omnix-frame");
meta.setAttribute("content", workerData?.secret ?? "");
head.append(meta, new El("script"));
html.style.setProperty = (name, value) => (html.style[name] = value);
const document = {
  documentElement: html,
  head,
  body,
  createElement: (tag) => new El(tag),
  createTextNode: (text) => Object.assign(new El("#text"), { ownText: String(text) }),
  querySelector: (sel) => html.querySelector(sel),
  querySelectorAll: (sel) => html.querySelectorAll(sel),
  getElementById: () => null,
};

// node imports data: URLs, not blob: ones, so a blob is its text as one.
class Blob {
  constructor(parts, opts) {
    this.parts = parts;
    this.type = opts?.type ?? "";
  }
}
const createObjectURL = (blob) => {
  const bytes = Buffer.concat(blob.parts.map((p) => Buffer.from(typeof p === "string" ? p : new Uint8Array(p))));
  return `data:${blob.type.split(";")[0] || "application/octet-stream"};base64,${bytes.toString("base64")}`;
};
URL.createObjectURL = createObjectURL;
URL.revokeObjectURL = () => {};

// A bundle's failures are logged in its frame; the test reads what it
// reports, not its console.
console.error = () => {};

const listeners = [];
const gestures = [];
const parent = { postMessage: (msg) => parentPort.postMessage(msg) };
Object.assign(globalThis, {
  window: globalThis,
  document,
  parent,
  Blob,
  addEventListener: (type, fn) => (type === "message" ? listeners : gestures).push(fn),
});

const find = (sel) => body.querySelector(sel);
parentPort.on("message", (msg) => {
  if (msg?.__test === "text") {
    parentPort.postMessage({ __test: "text", id: msg.id, text: body.textContent, theme: html.getAttribute("data-theme") });
    return;
  }
  if (msg?.__test === "eval") {
    // A bundle's own reach, read from inside its realm.
    let value;
    try {
      value = String(new Function(msg.code)());
    } catch (err) {
      value = `threw ${err?.message ?? err}`;
    }
    parentPort.postMessage({ __test: "eval", id: msg.id, value });
    return;
  }
  if (msg?.__test === "gesture") {
    // The person's own click in the frame, as the browser marks it.
    for (const fn of gestures) fn({ type: "pointerdown", isTrusted: true });
    parentPort.postMessage({ __test: "gesture", id: msg.id });
    return;
  }
  if (msg?.__test === "click") {
    const node = find(msg.selector);
    Promise.resolve(node?.dispatch("click")).then(() => parentPort.postMessage({ __test: "click", id: msg.id, found: !!node }));
    return;
  }
  for (const fn of listeners) fn({ data: msg, source: parent, origin: "null" });
});

frameRuntime(globalThis);

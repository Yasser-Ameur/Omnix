// Plugin frames for the node tests: the fake DOM's
// <iframe> runs each frame plugins.js makes in a worker thread of its own
// (dev/plugin_frame_worker.mjs), a separate realm that reaches the page only
// by messages, as a sandboxed frame does. A test calls `installFrames()`
// before it imports ui/js/plugins.js, so the host's message listener lands
// on the window this installs. A plugin repository's own UI tests (Omnix
// Bots' tests/ui) load their bundle the same way.
//
//   installFrames() -> {window, frames(), text(frame), click(frame, sel),
//                       deliver(event), settle(ms), close()}
// A frame is live while its <iframe> is in the page: one taken out answers
// a null contentWindow, as a detached frame does, and its worker ends.

import { Worker } from "node:worker_threads";
import { El } from "./fake_dom.mjs";

const WORKER = new URL("./plugin_frame_worker.mjs", import.meta.url);

export function installFrames() {
  const listeners = [];
  const window = globalThis.window ?? {};
  window.addEventListener = (type, fn) => type === "message" && listeners.push(fn);
  globalThis.window = window;
  const deliver = (event) => listeners.forEach((fn) => fn(event));
  const all = new Set();
  let asks = 0;
  const waiting = new Map();

  const connected = (el) => {
    const doc = globalThis.document;
    for (let node = el; node; node = node.parentNode) if (node === doc.body || node === doc.head) return true;
    return false;
  };

  Object.defineProperty(El.prototype, "srcdoc", {
    configurable: true,
    get() {
      return this._srcdoc;
    },
    set(html) {
      this._srcdoc = html;
      if (this.tag !== "iframe" || this._worker) return;
      const frame = this;
      const secret = /name="omnix-frame" content="([0-9a-f]*)"/.exec(html)?.[1] ?? "";
      const worker = new Worker(WORKER, { workerData: { secret } });
      worker.unref();
      frame._worker = worker;
      const proxy = { postMessage: (msg) => worker.postMessage(msg) };
      frame._queue = [];
      frame._proxy = proxy;
      all.add(frame);
      worker.on("message", (msg) => {
        if (msg?.__test) {
          waiting.get(msg.id)?.(msg);
          waiting.delete(msg.id);
          return;
        }
        // As a browser loads a frame only once it is in the page, what a
        // frame says before then waits for it to be put there.
        frame._queue.push(msg);
        flush(frame);
      });
      worker.on("error", (err) => console.log(`frame worker failed: ${err?.stack ?? err}`));
    },
  });
  Object.defineProperty(El.prototype, "isConnected", {
    configurable: true,
    get() {
      return connected(this);
    },
  });
  Object.defineProperty(El.prototype, "contentWindow", {
    configurable: true,
    get() {
      if (!this._proxy) return null;
      if (connected(this)) return this._proxy;
      // A frame out of the page has ended; its realm goes with it.
      if (this._worker && this._srcdoc && this.parentNode == null) {
        this._worker.terminate();
        this._worker = null;
        all.delete(this);
      }
      return null;
    },
  });

  const flush = (frame) => {
    if (!frame._worker) return;
    if (!connected(frame)) {
      if (!frame._waiting) frame._waiting = setTimeout(() => ((frame._waiting = null), flush(frame)), 10).unref();
      return;
    }
    // A browser fires the frame's `load` once its srcdoc is in.
    if (!frame._loaded) {
      frame._loaded = true;
      frame.dispatch("load");
    }
    for (const msg of frame._queue.splice(0)) deliver({ data: msg, source: frame._proxy, origin: "null" });
  };

  const ask = (frame, msg) =>
    new Promise((resolve) => {
      const id = ++asks;
      waiting.set(id, resolve);
      frame._worker?.postMessage({ ...msg, id });
      if (!frame._worker) resolve({});
    });

  return {
    window,
    deliver,
    // The frames in the page now, in no order.
    frames: () => [...all].filter((f) => connected(f)),
    text: (frame) => ask(frame, { __test: "text" }).then((m) => m.text ?? null),
    theme: (frame) => ask(frame, { __test: "text" }).then((m) => m.theme ?? null),
    click: (frame, selector) => ask(frame, { __test: "click", selector }).then((m) => m.found ?? false),
    // The person's trusted pointerdown inside the frame.
    gesture: (frame) => ask(frame, { __test: "gesture" }),
    // Runs `code` (a function body) inside the frame's realm.
    evaluate: (frame, code) => ask(frame, { __test: "eval", code }).then((m) => m.value ?? null),
    // What a frame says, as if from its own window: its secret is the
    // test's to give or leave out.
    say: (frame, data) => deliver({ data, source: frame._proxy, origin: "null" }),
    settle: (ms = 60) => new Promise((r) => setTimeout(r, ms)),
    close() {
      for (const frame of all) frame._worker?.terminate();
      all.clear();
    },
  };
}

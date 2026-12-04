// The runtime inside every plugin frame (docs/omnix.md 4.17). plugins.js
// writes each frame's srcdoc with this one function inlined as
// `(frameRuntime)(window)`, so it must reach nothing outside its own body: no
// import, no module binding. The frame is an `<iframe
// sandbox="allow-scripts">` with an opaque origin and a CSP that opens no
// connection, so the only way out is `win.parent.postMessage`.
//
// It first takes the secret the host wrote into its srcdoc's
// `<meta name="omnix-frame">`, which goes on every message it sends, and
// removes that meta and its own script, so the bundle never reads the
// secret and a page the frame navigates to never has it; it deletes
// WebRTC, which reaches a peer past the CSP. Then it says hello, takes its
// `init` (the plugin id, the slot it draws, the bundle's script and style,
// the page's stylesheets and theme, whether it is shown), imports the script from a blob of its
// own, takes the one register, runs `activate`, then draws its slot (or,
// in the main frame, describes the spec to the host as data), and answers
// the host's invokes and events from then on.

export function frameRuntime(win) {
  const doc = win.document;
  const host = win.parent;
  const meta = [...doc.querySelectorAll("meta")].find((m) => m.getAttribute("name") === "omnix-frame");
  const secret = meta?.getAttribute("content") ?? "";
  meta?.remove();
  for (const script of [...doc.querySelectorAll("script")]) script.remove();
  for (const name of ["RTCPeerConnection", "webkitRTCPeerConnection", "RTCDataChannel"]) {
    try {
      delete win[name];
    } catch {
      // Not configurable here; the CSP and the app's WebRTC policy stand.
    }
  }
  forbidFrames();

  // The person's last gesture in this frame: a trusted pointerdown, click
  // or keydown, seen first, before anything the bundle adds. A call that
  // needs the person (`columns.toggle`) carries its age.
  let lastGesture = -Infinity;
  for (const type of ["pointerdown", "click", "keydown"]) {
    win.addEventListener(type, (e) => {
      if (e.isTrusted) lastGesture = Date.now();
    }, true);
  }

  // No frame inside a plugin frame: a child's window, even an about:blank
  // one no CSP blocks, would hand the bundle a fresh realm with its WebRTC
  // and its prototypes whole. Every way the DOM makes one throws, each
  // patch non-configurable so the bundle cannot put the original back,
  // and a mutation observer removes any that some other path still makes.
  function forbidFrames() {
    // The node tests' frames are worker threads with a fake DOM, which has
    // no prototypes to guard and makes no frame.
    if (typeof win.Document !== "function" || typeof win.Element !== "function") return;
    const TAGS = ["iframe", "frame", "object", "embed", "portal", "fencedframe"];
    const SELECTOR = TAGS.join(", ");
    const framed = (name) => TAGS.includes(String(name ?? "").toLowerCase());
    const refuse = () => {
      throw new win.DOMException("a plugin frame holds no frame of its own", "NotSupportedError");
    };
    const lock = (proto, name, value) => {
      if (proto) Object.defineProperty(proto, name, { value, writable: false, configurable: false });
    };
    // A node holding a frame element, itself, in its subtree or in a
    // template's content at any depth.
    const holds = (node) => {
      if (!node || typeof node !== "object") return false;
      if (node.nodeType === 1 && framed(node.localName)) return true;
      if (typeof node.querySelector !== "function") return false;
      if (node.querySelector(SELECTOR)) return true;
      for (const template of node.querySelectorAll("template")) if (holds(template.content)) return true;
      return false;
    };
    const { Document, Node, Element, DocumentFragment, ShadowRoot, HTMLIFrameElement } = win;
    const createElement = Document.prototype.createElement;
    const createElementNS = Document.prototype.createElementNS;
    const innerHTML = Object.getOwnPropertyDescriptor(Element.prototype, "innerHTML");
    // Markup holding a frame, read in an inert template.
    const markupHolds = (html) => {
      const template = createElement.call(doc, "template");
      innerHTML.set.call(template, String(html));
      return holds(template.content);
    };
    lock(Document.prototype, "createElement", function (name, ...rest) {
      if (framed(name)) refuse();
      return createElement.call(this, name, ...rest);
    });
    lock(Document.prototype, "createElementNS", function (ns, name, ...rest) {
      if (framed(String(name ?? "").split(":").pop())) refuse();
      return createElementNS.call(this, ns, name, ...rest);
    });
    const guardNodes = (proto, name, pick) => {
      const original = proto?.[name];
      if (typeof original !== "function") return;
      lock(proto, name, function (...args) {
        if (pick(args).some(holds)) refuse();
        return original.apply(this, args);
      });
    };
    for (const name of ["appendChild", "insertBefore", "replaceChild"]) guardNodes(Node.prototype, name, (args) => [args[0]]);
    for (const proto of [Element.prototype, Document.prototype, DocumentFragment.prototype]) {
      for (const name of ["append", "prepend", "replaceChildren", "before", "after", "replaceWith"]) guardNodes(proto, name, (args) => args);
    }
    guardNodes(Element.prototype, "insertAdjacentElement", (args) => [args[1]]);
    const guardMarkup = (proto, name, pick) => {
      const original = proto?.[name];
      if (typeof original !== "function") return;
      lock(proto, name, function (...args) {
        if (markupHolds(pick(args))) refuse();
        return original.apply(this, args);
      });
    };
    guardMarkup(Element.prototype, "insertAdjacentHTML", (args) => args[1]);
    guardMarkup(Element.prototype, "setHTMLUnsafe", (args) => args[0]);
    guardMarkup(ShadowRoot?.prototype, "setHTMLUnsafe", (args) => args[0]);
    for (const proto of [Element.prototype, ShadowRoot?.prototype]) {
      for (const name of ["innerHTML", "outerHTML"]) {
        const own = proto && Object.getOwnPropertyDescriptor(proto, name);
        if (!own?.set) continue;
        Object.defineProperty(proto, name, {
          get: own.get,
          set(html) {
            if (markupHolds(html)) refuse();
            own.set.call(this, html);
          },
          configurable: false,
        });
      }
    }
    for (const name of ["write", "writeln", "open"]) lock(Document.prototype, name, refuse);
    for (const name of ["contentWindow", "contentDocument"]) {
      if (HTMLIFrameElement) Object.defineProperty(HTMLIFrameElement.prototype, name, { get: () => null, configurable: false });
    }
    new win.MutationObserver((records) => {
      for (const record of records) {
        for (const node of record.addedNodes) {
          if (node.nodeType !== 1) continue;
          if (framed(node.localName)) node.remove();
          else for (const inner of node.querySelectorAll?.(SELECTOR) ?? []) inner.remove();
        }
      }
    }).observe(doc.documentElement, { childList: true, subtree: true });
  }
  let init = null;
  let spec = null;
  let loading = false;
  let api = null;
  let root = null;
  let nextCall = 1;
  const pending = new Map();
  const subs = [];
  const listeners = [];
  // Whether the frame is on screen, as `onVisible` reads it: a tab frame
  // follows its tab, every other frame is shown.
  let visible = true;
  const watchers = [];

  const post = (msg) => host.postMessage({ ...msg, secret }, "*");
  const reasonOf = (err) => err?.reason ?? err?.message ?? String(err);
  const log = (what, err) => {
    try {
      win.console.error(`plugin ${init?.id}: ${what} failed`, err);
    } catch {
      // No console to write to.
    }
  };
  // Plugin code the host or a timer calls: a throw or a rejection is
  // logged, never left unhandled.
  const guard = (what, fn) => {
    try {
      const out = fn();
      if (typeof out?.then === "function") out.then(null, (err) => log(what, err));
    } catch (err) {
      log(what, err);
    }
  };

  function register(given) {
    if (!loading) throw new Error("window.omnix.plugins.register was called outside a plugin's load");
    if (given?.id !== init.id) throw new Error(`it registered as ${given?.id}, not ${init.id}`);
    if (spec) throw new Error(`${init.id} registered twice`);
    // A copy, so a getter on the spec runs once, here, and a throw fails
    // the frame instead of every later read.
    spec = { ...given };
    return api;
  }
  win.omnix = Object.freeze({ plugins: Object.freeze({ register }) });

  // One bridged call; the host answers every one with a `result`.
  function call(method, args, extra = {}) {
    const id = nextCall++;
    return new Promise((resolve, reject) => {
      pending.set(id, { resolve, reject });
      try {
        post({ ...extra, type: "call", id, method, args });
      } catch (err) {
        // A body the structured clone refuses (a function, a node).
        pending.delete(id);
        reject(err);
      }
    });
  }

  function settle({ id, ok, value, error }) {
    const waiter = pending.get(id);
    if (!waiter) return;
    pending.delete(id);
    if (ok) {
      waiter.resolve(value);
      return;
    }
    const err = new Error(error?.message ?? "the host refused the call");
    err.status = error?.status ?? undefined;
    err.reason = error?.reason ?? null;
    waiter.reject(err);
  }

  // A bundle file: text as it is, anything else as a blob URL of this
  // frame's own, which its CSP lets an <img> or a font load.
  function asAsset(found) {
    if (typeof found?.text === "string") return { mime: found.mime, text: found.text };
    const blob = new win.Blob([found?.bytes ?? new ArrayBuffer(0)], { type: found?.mime ?? "" });
    return { mime: found?.mime, url: win.URL.createObjectURL(blob) };
  }

  const sendSubs = () => post({ type: "subscribe", kinds: [...new Set(subs.map((s) => s.kind))] });
  const timer = (arm, disarm) => (fn, ms) => {
    const handle = arm(() => guard("a timer", fn), ms);
    return () => disarm(handle);
  };

  function makeApi() {
    return Object.freeze({
      id: init.id,
      slot: init.slot,
      request: (method, path, body) => call("request", [String(method), path, body ?? null]),
      asset: (file) => call("asset", [file]).then(asAsset),
      decide: (session, turn, toolCallId, allow, note) =>
        call("decide", [session, turn ?? null, toolCallId, allow === true, note ?? null]),
      on(kind, handler) {
        if (typeof handler !== "function") return () => {};
        const sub = { kind: String(kind), handler };
        subs.push(sub);
        sendSubs();
        return () => {
          const at = subs.indexOf(sub);
          if (at < 0) return;
          subs.splice(at, 1);
          sendSubs();
        };
      },
      send(data) {
        post({ type: "send", data });
      },
      // Opens a session the plugin drives in the main transcript.
      openSession: (session) => call("openSession", [session]),
      // The session on screen, `{id, cwd}`, or null; read only.
      activeSession: () => call("activeSession", []),
      // A draft in the composer the user still has to send.
      composer: Object.freeze({ set: (text) => call("composerSet", [text]) }),
      // The right column, through the header's own toggle.
      columns: Object.freeze({
        toggle: (side) => call("columnsToggle", [side], { gestureAge: Date.now() - lastGesture }),
      }),
      // Called at once with whether the frame is shown, then on each change.
      onVisible(handler) {
        if (typeof handler !== "function") return () => {};
        watchers.push(handler);
        guard("its visibility handler", () => handler(visible));
        return () => {
          const at = watchers.indexOf(handler);
          if (at >= 0) watchers.splice(at, 1);
        };
      },
      onMessage(handler) {
        if (typeof handler !== "function") return () => {};
        listeners.push(handler);
        return () => {
          const at = listeners.indexOf(handler);
          if (at >= 0) listeners.splice(at, 1);
        };
      },
      setTimeout: timer(win.setTimeout.bind(win), win.clearTimeout.bind(win)),
      setInterval: timer(win.setInterval.bind(win), win.clearInterval.bind(win)),
    });
  }

  function setVisible(now) {
    if (now === visible) return;
    visible = now;
    for (const handler of [...watchers]) guard("its visibility handler", () => handler(now));
  }

  function setTheme(theme) {
    if (typeof theme === "string") doc.documentElement.setAttribute("data-theme", theme);
    else doc.documentElement.removeAttribute("data-theme");
  }

  function addStyle(text) {
    if (typeof text !== "string" || text === "") return;
    const style = doc.createElement("style");
    style.textContent = text;
    doc.head.appendChild(style);
  }

  // Undoes what the page's own rules do to <html> and <body> (the app's
  // grid, its ground, its fixed height) and to the slot's own element (a
  // transcript line's margin, a card body's rule), so only the frame's
  // content takes room. A pane and a tab fill their frame and their root
  // scrolls.
  function resetStyle(slot) {
    const fill = slot === "pane" || slot === "tab";
    return [
      `html, body { margin: 0; padding: 0; background: transparent; height: ${fill ? "100%" : "auto"}; overflow: hidden; }`,
      "body { display: flow-root; }",
      "body > .plugin-pane { height: 100%; min-height: 0; }",
      "body > .plugin-tab-body { height: 100%; min-height: 0; overflow-y: auto; box-sizing: border-box; }",
      ".plugin-frame-root.line { margin: 0; }",
      ".plugin-frame-items > div + div { margin-top: var(--space-3); }",
      ".plugin-frame-root.plugin-card-body:not(:empty) { margin: 0; padding: 0; border: 0; }",
    ].join("\n");
  }

  // Nested elements for `wrap`'s class lists, outermost first; the last
  // is the root a slot draws into.
  function buildRoot(wrap, slot) {
    let parent = doc.body;
    const lists = Array.isArray(wrap) && wrap.length > 0 ? wrap : [""];
    for (const classes of lists) {
      const el = doc.createElement("div");
      el.className = String(classes ?? "");
      parent.appendChild(el);
      parent = el;
    }
    parent.classList.add("plugin-frame-root");
    if (slot === "items") parent.classList.add("plugin-frame-items");
    return parent;
  }

  // Every slot but the hidden main frame, the pane (which fills its share
  // of the column) and the tab (which fills the sidebar's body) says how
  // tall it drew, whenever that changes.
  function watchSize() {
    if (init.slot === "main" || init.slot === "pane" || init.slot === "tab") return;
    let last = -1;
    let queued = false;
    const measure = () => {
      queued = false;
      const height = Math.ceil(doc.body.getBoundingClientRect?.().height ?? 0);
      if (height === last) return;
      last = height;
      post({ type: "size", height });
    };
    const soon = () => {
      if (queued) return;
      queued = true;
      // A timer, not a frame callback: Chromium holds back animation
      // frames in a frame that has no height yet, which is every frame here
      // before its first size.
      win.setTimeout(measure, 0);
    };
    if (typeof win.ResizeObserver === "function") new win.ResizeObserver(soon).observe(doc.body);
    // Chromium holds back rendering, and so the ResizeObserver, in a
    // cross-origin frame it thinks is off screen, as a frame with no height
    // yet is; a change to the DOM still says what the frame drew.
    if (typeof win.MutationObserver === "function") {
      new win.MutationObserver(soon).observe(root, { childList: true, subtree: true, attributes: true, characterData: true });
    }
    measure();
  }

  // The page's own viewport height, as `--page-vh` (one hundredth of it),
  // since `vh` inside a frame is the frame's own height.
  function setViewport(height) {
    if (Number.isFinite(height)) doc.documentElement.style.setProperty("--page-vh", `${height / 100}px`);
  }

  async function load(script) {
    if (typeof script !== "string") throw new Error("its bundle has no script");
    const url = win.URL.createObjectURL(new win.Blob([script], { type: "text/javascript" }));
    loading = true;
    try {
      await import(url);
    } finally {
      loading = false;
      win.URL.revokeObjectURL(url);
    }
    if (!spec) throw new Error("it never called window.omnix.plugins.register");
  }

  // What the host may draw for this plugin, as data: each field read once,
  // inside a try, so a getter or a Proxy costs that entry alone.
  function describe() {
    const read = (what, fn, fallback) => {
      try {
        return fn();
      } catch (err) {
        log(`reading ${what}`, err);
        return fallback;
      }
    };
    // A section or pane whose own object throws when read still has its
    // place, where the host draws its failed row.
    const box = (name) => {
      const v = spec[name];
      if (!v || typeof v !== "object") return null;
      try {
        const title = v.title;
        return { title: title == null ? null : String(title) };
      } catch (err) {
        log(`reading ${name}`, err);
        return { title: null, error: reasonOf(err) };
      }
    };
    const list = (name, fields) => {
      const raw = read(name, () => spec[name], null);
      if (!Array.isArray(raw)) return [];
      const out = [];
      const length = read(name, () => raw.length, 0);
      for (let index = 0; index < length; index += 1) {
        const entry = read(name, () => raw[index], null);
        if (!entry || typeof entry !== "object") continue;
        const got = read(`${name}[${index}]`, () => fields(entry), null);
        if (got) out.push({ index, ...got });
      }
      return out;
    };
    const action = (a) => ({
      label: a.label == null ? null : String(a.label),
      icon: typeof a.icon === "string" ? a.icon : null,
    });
    const renderers = read("renderers", () => {
      const map = spec.renderers;
      if (!map || typeof map !== "object") return [];
      return Object.keys(map).filter((kind) => read(`renderers.${kind}`, () => typeof map[kind] === "function", false));
    }, []);
    return {
      sidebar: box("sidebar"),
      tab: box("tab"),
      pane: box("pane"),
      chatEmpty: box("chatEmpty"),
      chatEnd: box("chatEnd"),
      headerActions: list("headerActions", action),
      composerActions: list("composerActions", action),
      slashCommands: list("slashCommands", (c) => {
        const { name, description } = c;
        return typeof name === "string" && /^[a-z-]+$/.test(name) ? { name, description: String(description ?? "") } : null;
      }),
      renderers,
      settings: read("settings", () => typeof spec.settings === "function", false),
    };
  }

  async function draw() {
    const { slot } = init;
    if (slot === "sidebar" || slot === "pane" || slot === "tab") return spec[slot].render(root, api);
    if (slot === "settings") return spec.settings(root, api);
    if (slot === "chat-empty") return spec.chatEmpty.render(root, api);
    if (slot === "chat-end") return spec.chatEnd.render(root, api);
    if (slot === "items") drawItems(0, init.items);
    return undefined;
  }

  // An item run: each item in a `div` of its own under the root, drawn in
  // order, each answered with `drawn`. A `truncate` bumps `runGen`, so a
  // draw still going for an item that left writes nothing more.
  let runGen = 0;
  let drawing = Promise.resolve();
  function drawItems(from, items) {
    const gen = runGen;
    (Array.isArray(items) ? items : []).forEach((item, i) => {
      const index = from + i;
      const node = doc.createElement("div");
      node.dataset.pluginKind = String(item?.kind ?? "");
      node.dataset.index = String(index);
      root.appendChild(node);
      drawing = drawing.then(async () => {
        if (gen !== runGen) return;
        let error = null;
        try {
          await spec.renderers[item.kind](item.data, node, api);
        } catch (err) {
          log(`its ${item?.kind} renderer`, err);
          error = reasonOf(err) || "it failed";
        }
        if (gen === runGen) post({ type: "drawn", index, error });
      });
    });
  }

  function truncate(length) {
    runGen += 1;
    for (const node of [...root.children]) if (Number(node.dataset.index) >= length) node.remove();
  }

  async function start(given) {
    init = given;
    visible = given.slot !== "tab" || given.visible === true;
    api = makeApi();
    setTheme(given.theme);
    // The page's phone layout, so a bundle's own rules can size its
    // targets for a thumb (`html.phone`).
    if (given.phone === true) doc.documentElement.classList.add("phone");
    setViewport(given.viewport);
    addStyle(given.css);
    addStyle(resetStyle(given.slot));
    addStyle(given.style);
    root = buildRoot(given.wrap, given.slot);
    watchSize();
    let error = null;
    let descriptor;
    try {
      await load(given.script);
      if (typeof spec.activate === "function") await spec.activate(api);
      if (given.slot === "main") descriptor = describe();
      else await draw();
    } catch (err) {
      log(given.slot === "main" ? "its load" : `its ${given.slot}`, err);
      error = reasonOf(err) || "it failed";
    }
    post({ type: "ready", descriptor, error });
  }

  async function invoke({ id, what, index, args }) {
    let error = null;
    try {
      if (what === "slash") {
        const command = spec.slashCommands[index];
        await command.run.call(command, typeof args === "string" ? args : "", api);
      } else if (what === "header" || what === "composer") {
        const action = spec[`${what}Actions`][index];
        await action.run.call(action, api);
      } else {
        throw new Error(`no ${what} to run`);
      }
    } catch (err) {
      log(what, err);
      error = reasonOf(err) || "it failed";
    }
    post({ type: "done", id, error });
  }

  win.addEventListener("message", (e) => {
    if (e.source !== host) return;
    const msg = e.data;
    if (!msg || typeof msg !== "object") return;
    if (msg.type === "init") {
      if (!init) start(msg);
      return;
    }
    if (!init) return;
    if (msg.type === "result") settle(msg);
    else if (msg.type === "theme") setTheme(msg.theme);
    else if (msg.type === "viewport") setViewport(msg.height);
    else if (msg.type === "visible" && init.slot === "tab") setVisible(msg.visible === true);
    else if (msg.type === "items" && init.slot === "items" && spec) drawItems(msg.from, msg.items);
    else if (msg.type === "truncate" && init.slot === "items") truncate(msg.length);
    else if (msg.type === "invoke" && init.slot === "main" && spec) invoke(msg);
    else if (msg.type === "event") {
      for (const sub of [...subs]) {
        if (sub.kind === msg.kind || sub.kind === "*") {
          guard(`its ${msg.kind} handler`, () => sub.handler(msg.data, { session: msg.session, kind: msg.kind }));
        }
      }
    } else if (msg.type === "message") {
      for (const handler of [...listeners]) guard("its message handler", () => handler(msg.data, { slot: msg.slot }));
    }
  });
  post({ type: "hello" });
}

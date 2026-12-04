// Mods (docs/omnix.md 4.18): what the mods draw on the desktop. The
// server sends each drawing as a `mod.ui` frame on `GET /events` (this
// client is the `desktop` surface), a tree it already checked against the
// desktop's elements; this module draws it with the DOM, one function per
// element, and posts a press, an input or a select back to the mod as
// `POST /mods/{name}/ui/press|input|select`. A pane is a card in the right
// column with the column's own expand and close controls (a close is the
// person's, `POST /mods/{name}/ui/close`), the band sits above the
// composer, each mod's status for the session on screen under it, a toast
// joins the notices list for its `timeoutMs`, and a `ToolUse`,
// `ToolResult` or `InfoNotice` drawing takes the place of the engine's own
// for its row. Frames are live state: nothing here is logged or kept
// across a reload.

import * as api from "./api.js";

// The toasts held behind a `holdToasts` pane at most.
const HELD = 50;

const state = {
  panes: new Map(), // `${mod} ${id}` -> {mod, requestId, tree, props, title}
  bands: new Map(), // session -> drawing
  hints: new Map(), // session -> drawing
  sites: new Map(), // `${component} ${requestId}` -> drawing
  statuses: new Map(), // `${mod} ${session}` -> {mod, session, text}
  held: [], // toasts waiting behind a holdToasts pane
  toasts: [], // the notice cards the toasts made, still up
  list: [],
};

let ui = null;

// `{rightcol, composer, transcript, notices, session(), openColumn(),
// panel?, openLink?, markdown?}`: the nodes the drawings go into, the
// active session's id, and the app's own right column card, link opener
// and markdown renderer (each optional, a plain stand in without).
export function installMods(given) {
  ui = { ...given };
  const doc = ui.document ?? document;
  ui.panesEl = doc.createElement("div");
  ui.panesEl.className = "mods-panes";
  ui.rightcol?.appendChild(ui.panesEl);
  ui.bandEl = doc.createElement("div");
  ui.bandEl.className = "mods-band";
  ui.bandEl.hidden = true;
  ui.statusEl = doc.createElement("div");
  ui.statusEl.className = "mods-status";
  ui.statusEl.hidden = true;
  if (ui.composer?.parentNode) {
    ui.composer.parentNode.insertBefore(ui.bandEl, ui.composer);
    ui.composer.parentNode.insertBefore(ui.statusEl, ui.composer.nextSibling);
  }
  // A tool or notice card the transcript adds may be a site a mod drew:
  // draw again on the transcript's own changes, never on the drawings'
  // (a change inside a `.mods-site`, or one that only adds or removes
  // one), or each draw would wake the next.
  if (ui.transcript && globalThis.MutationObserver) {
    const own = (r) =>
      r.target?.closest?.(".mods-site") ||
      [...(r.addedNodes ?? []), ...(r.removedNodes ?? [])].every((n) => n.classList?.contains?.("mods-site"));
    new MutationObserver((records) => {
      if (records.some((r) => !own(r))) drawSites();
    }).observe(ui.transcript, { childList: true, subtree: true });
  }
  return ui;
}

// The active session changed: its band, hint and statuses show.
export function modsSessionChanged() {
  drawBand();
  drawStatus();
}

const paneKey = (mod, id) => `${mod} ${id}`;

// One `mod.*` frame.
export function onModFrame(type, data) {
  if (!data) return;
  // A snapshot follows: what it does not carry is gone (closed while this
  // client lagged or was away).
  if (type === "mod.reset") {
    state.panes.clear();
    state.bands.clear();
    state.hints.clear();
    state.sites.clear();
    state.statuses.clear();
    // A toast on screen stays: it was shown, not drawn.
    drawPanes();
    drawBand();
    drawStatus();
    drawSites();
    return;
  }
  if (type === "mod.list") {
    state.list = Array.isArray(data.mods) ? data.mods : [];
    return;
  }
  if (type === "mod.status") {
    if (typeof data.text === "string") {
      state.statuses.set(`${data.mod} ${data.session ?? ""}`, { mod: data.mod, session: data.session ?? null, text: data.text });
    } else {
      for (const [key, s] of state.statuses) if (s.mod === data.mod) state.statuses.delete(key);
    }
    drawStatus();
    return;
  }
  if (type === "mod.toast") {
    toast(data);
    return;
  }
  if (type === "mod.log") {
    // A row in the transcript of the session it names, when that is the
    // one on screen; a timer's row (no session) or another session's is a
    // flash line.
    if (data.to !== "debug") {
      const line = `${data.mod}: ${data.text}`;
      if (ui?.logRow && data.session && data.session === ui.session?.()) ui.logRow(line);
      else ui?.onLog?.(line);
    }
    return;
  }
  if (type !== "mod.ui") return;
  const gone = data.closed === true || !data.tree || typeof data.tree !== "object";
  const drawing = { mod: data.mod, requestId: data.requestId, session: data.session ?? null, props: data.props ?? {}, tree: data.tree };
  if (data.component === "Pane") {
    const key = paneKey(data.mod, data.requestId);
    const fresh = !state.panes.has(key);
    if (gone) state.panes.delete(key);
    else state.panes.set(key, { ...drawing, title: data.props?.title ?? data.requestId });
    drawPanes(!gone && fresh && drawing.props.focus === true ? key : null);
    if (gone) release();
  } else if (data.component === "AbovePrompt") {
    if (gone) state.bands.delete(data.requestId);
    else state.bands.set(data.requestId, drawing);
    drawBand();
  } else if (data.component === "PromptHint") {
    if (gone) state.hints.delete(data.requestId);
    else state.hints.set(data.requestId, drawing);
    drawStatus();
  } else {
    const key = `${data.component} ${data.requestId}`;
    if (gone) state.sites.delete(key);
    else state.sites.set(key, { ...drawing, component: data.component });
    drawSites();
  }
}

// A toast: a notice card for its `timeoutMs`, or held while a
// `holdToasts` pane is open.
function toast(data) {
  if ([...state.panes.values()].some((p) => p.props?.holdToasts === true)) {
    state.held.push(data);
    if (state.held.length > HELD) state.held.shift();
    return;
  }
  const item = ui?.notices?.add({
    kind: "mod",
    session: data.session ?? ui?.session?.() ?? "",
    title: data.mod,
    body: String(data.text ?? ""),
  });
  if (!item) return;
  state.toasts.push(item);
  const ms = Number(data.timeoutMs);
  if (Number.isFinite(ms) && ms > 0) {
    setTimeout(() => {
      ui?.notices?.remove?.(item);
      const at = state.toasts.indexOf(item);
      if (at >= 0) state.toasts.splice(at, 1);
    }, ms);
  }
}

// The held toasts show once no holdToasts pane is open.
function release() {
  if ([...state.panes.values()].some((p) => p.props?.holdToasts === true)) return;
  const held = state.held.splice(0);
  for (const data of held) toast(data);
}

// The mods' commands as the composer's `/` menu rows: `run` posts the
// command and shows its answer as a local notice line.
export function modSlashRows() {
  const rows = [];
  for (const mod of state.list) {
    for (const command of mod.commands ?? []) {
      rows.push({
        name: command.name,
        desc: `${command.description ?? ""} (${mod.name})`,
        mod: mod.name,
        run: async (self, args) => {
          const session = ui?.session?.();
          if (!session) return;
          try {
            const answer = await api.modCommand(session, command.name, args ?? "");
            if (answer?.text) self.notice(answer.text);
          } catch (err) {
            self.notice(`/${command.name}: ${err?.message ?? err}`);
          }
        },
      });
    }
  }
  return rows;
}

// The mods `GET /mods` would list, as the frames keep them.
export function modsList() {
  return state.list;
}

// The person closes a pane: the mod's `ui.close` hooks may keep it.
function closePane(pane) {
  api
    .modEvent(pane.mod, "close", { id: pane.requestId })
    .catch((err) => ui?.onLog?.(`${pane.mod}: ${err?.message ?? err}`));
}

// A card with a title, expand and close controls: the right column's own
// when the app gave it, else the same markup.
function card(title, onClose, doc) {
  if (ui?.panel) return ui.panel(title, { onExpand: () => {}, onClose });
  const el = doc.createElement("div");
  el.className = "rightcol-panel";
  const header = doc.createElement("div");
  header.className = "panel-header";
  const label = doc.createElement("span");
  label.className = "panel-title";
  label.textContent = title;
  const actions = doc.createElement("span");
  actions.className = "panel-header-actions";
  const close = doc.createElement("button");
  close.type = "button";
  close.className = "icon-button panel-close";
  close.setAttribute?.("aria-label", "Close");
  close.textContent = "\u00d7";
  close.addEventListener("click", onClose);
  actions.appendChild(close);
  header.append(label, actions);
  const body = doc.createElement("div");
  body.className = "panel-body";
  el.append(header, body);
  return { el, header, body };
}

function drawPanes(focusKey = null) {
  if (!ui?.panesEl) return;
  const doc = ui.document ?? document;
  ui.panesEl.replaceChildren();
  for (const [key, pane] of state.panes) {
    const { el, body } = card(pane.title, () => closePane(pane), doc);
    el.classList.add("mods-pane");
    el.dataset.mod = pane.mod;
    el.dataset.pane = pane.requestId;
    body.classList.add("mods-body");
    body.appendChild(renderTree(pane.tree, pane, doc));
    if (pane.props?.closeOnEscape === true) {
      el.addEventListener("keydown", (e) => {
        if (e.key === "Escape") {
          e.stopPropagation?.();
          closePane(pane);
        }
      });
    }
    ui.panesEl.appendChild(el);
    // `focus`: the pane's first control takes the keys, while the
    // composer is empty and has them.
    if (key === focusKey) {
      const active = doc.activeElement;
      const idle = !active || active === doc.body || (active.tagName === "TEXTAREA" && !active.value);
      const first = el.querySelector?.("button.mods-button, .mods-input input, .mods-select select");
      if (idle && first) queueMicrotask(() => first.focus?.());
    }
  }
  if (state.panes.size) ui.openColumn?.();
}

function drawBand() {
  if (!ui?.bandEl) return;
  const doc = ui.document ?? document;
  const band = state.bands.get(ui.session?.());
  ui.bandEl.replaceChildren();
  ui.bandEl.hidden = !band;
  if (band) ui.bandEl.appendChild(renderTree(band.tree, band, doc));
}

function drawStatus() {
  if (!ui?.statusEl) return;
  const doc = ui.document ?? document;
  ui.statusEl.replaceChildren();
  const session = ui.session?.();
  const hint = state.hints.get(session);
  if (hint) ui.statusEl.appendChild(renderTree(hint.tree, hint, doc));
  for (const s of state.statuses.values()) {
    if (s.session && s.session !== session) continue;
    const line = doc.createElement("div");
    line.className = "mods-status-line";
    line.textContent = `${s.mod}: ${s.text}`;
    ui.statusEl.appendChild(line);
  }
  ui.statusEl.hidden = ui.statusEl.children.length === 0;
}

// Each tool card or notice card a mod drew: the drawing in the engine's
// place (`.mods-drawn` hides the engine's own).
function drawSites() {
  if (!ui?.transcript) return;
  const doc = ui.document ?? document;
  // A drawing whose site no longer holds one goes, and its card shows the
  // engine's own again.
  for (const old of [...(ui.transcript.querySelectorAll?.(".mods-site") ?? [])]) {
    if (state.sites.has(old.dataset?.modsSite)) continue;
    const host = old.parentNode;
    old.remove?.();
    if (!host) continue;
    if (host.classList?.contains("notification-card") && host.dataset?.modsText !== undefined) {
      host.textContent = host.dataset.modsText;
    }
    if (![...(host.children ?? [])].some((c) => c.classList?.contains("mods-site"))) {
      host.classList?.remove("mods-drawn");
    }
  }
  for (const [key, site] of state.sites) {
    let host = null;
    if (site.component === "ToolUse" || site.component === "ToolResult") {
      host = ui.transcript.querySelector?.(`[data-call-id="${cssEscape(site.requestId)}"]`);
    } else if (site.component === "InfoNotice") {
      host = [...(ui.transcript.querySelectorAll?.(".notification-card") ?? [])].find(
        (el) => el.dataset.modsText === site.props?.text || el.textContent === site.props?.text,
      );
    }
    if (!host) continue;
    const cls = `mods-site-${site.component}`;
    let mine = [...host.children].find((c) => c.classList?.contains(cls));
    if (!mine) {
      mine = doc.createElement("div");
      mine.className = `mods-site ${cls}`;
      mine.dataset.modsSite = key;
      if (site.component === "ToolResult") host.appendChild(mine);
      else host.insertBefore(mine, host.firstChild);
    }
    // Drawn again only when its tree changed.
    const tree = JSON.stringify(site.tree);
    if (drawnTrees.get(mine) !== tree) {
      drawnTrees.set(mine, tree);
      mine.replaceChildren(renderTree(site.tree, site, doc));
    }
    // A notice card holds bare text, which no rule can hide: the drawing
    // takes the card whole, its text kept to find it again.
    if (host.classList.contains("notification-card")) {
      host.dataset.modsText = site.props?.text ?? "";
      // Every node counts, text too (`childNodes`).
      if (host.childNodes.length !== 1 || host.firstChild !== mine) host.replaceChildren(mine);
    }
    host.classList.add("mods-drawn");
  }
}

// The tree each site's drawing last drew, by its node.
const drawnTrees = new WeakMap();

function cssEscape(text) {
  return String(text).replace(/["\\]/g, "\\$&");
}

// ---- the elements -------------------------------------------------------

// The theme's colour keys, and the terminal's named colours, as the app's
// own tokens. As text colours every name but `inverseText` and `black`
// keeps 4.5:1 on every surface a mod draws on, in both themes (the accent
// names take --info, never the --accent fill, the muted ones --ink-2);
// those two are --ground, for text on a `backgroundColor` of the mod's
// choosing, whose pairs are not measured. Any other value draws in the
// default ink.
const THEME = {
  text: "var(--ink)",
  inverseText: "var(--ground)",
  inactive: "var(--ink-2)",
  subtle: "var(--ink-2)",
  suggestion: "var(--info)",
  success: "var(--ok)",
  error: "var(--danger)",
  warning: "var(--wait)",
  claude: "var(--info)",
  permission: "var(--info)",
  planMode: "var(--info)",
  autoAccept: "var(--info)",
  merged: "var(--info)",
  remember: "var(--info)",
  diffAdded: "var(--ok)",
  diffRemoved: "var(--danger)",
  green: "var(--ok)",
  red: "var(--danger)",
  yellow: "var(--wait)",
  blue: "var(--info)",
  cyan: "var(--info)",
  magenta: "var(--info)",
  gray: "var(--ink-2)",
  grey: "var(--ink-2)",
  white: "var(--ink)",
  black: "var(--ground)",
};

function colour(name) {
  return typeof name === "string" && Object.hasOwn(THEME, name) ? THEME[name] : null;
}

function textStyle(el, props) {
  const c = colour(props.color);
  if (c) el.style.color = c;
  const bg = colour(props.backgroundColor);
  if (bg) el.style.backgroundColor = bg;
  if (props.bold) el.style.fontWeight = "600";
  if (props.italic) el.style.fontStyle = "italic";
  const lines = [];
  if (props.underline) lines.push("underline");
  if (props.strikethrough) lines.push("line-through");
  if (lines.length) el.style.textDecoration = lines.join(" ");
  if (props.dimColor) el.classList.add("mods-dim");
}

// A cell is the terminal's unit; here a number is that many 8 px steps
// (`--space-2`), a string is passed as written.
function cells(n) {
  return typeof n === "number" ? `${n * 8}px` : n;
}

// `tree` as DOM; `drawing` names the mod and request a handler posts for.
export function renderTree(tree, drawing, doc = document) {
  if (typeof tree === "string") return doc.createTextNode(tree);
  const props = tree?.props ?? {};
  const kids = Array.isArray(tree?.children) ? tree.children : [];
  const make = ELEMENTS[tree?.type];
  if (!make) return doc.createTextNode("");
  return make(props, kids, drawing, doc);
}

function post(drawing, kind, handler, extra = {}) {
  if (!handler?.handle) return;
  api
    .modEvent(handler.mod ?? drawing.mod, kind, {
      requestId: drawing.requestId,
      element: handler.handle,
      surface: "desktop",
      ...extra,
    })
    .catch((err) => ui?.onLog?.(`${drawing.mod}: ${err?.message ?? err}`));
}

// The addresses a Link opens: the web and mail (the server refuses any
// other before a tree reaches here; this holds the line too).
const LINKABLE = /^(https?:\/\/|mailto:)/i;

const ELEMENTS = {
  Box(props, kids, drawing, doc) {
    const el = doc.createElement("div");
    el.className = "mods-box";
    if (props.display === "none") el.hidden = true;
    el.style.display = "flex";
    el.style.flexDirection = props.flexDirection ?? "row";
    for (const k of ["flexGrow", "flexShrink"]) if (typeof props[k] === "number") el.style[k] = String(props[k]);
    if (props.flexWrap) el.style.flexWrap = props.flexWrap;
    for (const k of ["alignItems", "alignSelf", "justifyContent"]) if (props[k]) el.style[k] = props[k];
    for (const k of ["gap", "columnGap", "rowGap"]) if (props[k] != null) el.style[k] = cells(props[k]);
    for (const k of ["width", "height", "minWidth", "minHeight"]) if (props[k] != null) el.style[k] = cells(props[k]);
    for (const kind of ["margin", "padding"]) {
      if (props[kind] != null) el.style[kind] = cells(props[kind]);
      if (props[`${kind}X`] != null) {
        el.style[`${kind}Left`] = cells(props[`${kind}X`]);
        el.style[`${kind}Right`] = cells(props[`${kind}X`]);
      }
      if (props[`${kind}Y`] != null) {
        el.style[`${kind}Top`] = cells(props[`${kind}Y`]);
        el.style[`${kind}Bottom`] = cells(props[`${kind}Y`]);
      }
      for (const side of ["Top", "Bottom", "Left", "Right"]) {
        if (props[`${kind}${side}`] != null) el.style[`${kind}${side}`] = cells(props[`${kind}${side}`]);
      }
    }
    const border = { single: "1px solid", round: "1px solid", bold: "2px solid", double: "3px double", classic: "1px dashed" }[props.borderStyle];
    if (border) {
      el.style.border = `${border} ${colour(props.borderColor) ?? "var(--line-strong)"}`;
      if (props.borderStyle === "round") el.style.borderRadius = "var(--radius)";
      if (props.borderDimColor) el.classList.add("mods-dim-border");
    }
    const bg = colour(props.backgroundColor);
    if (bg) el.style.backgroundColor = bg;
    if (props.overflow === "hidden") el.style.overflow = "hidden";
    for (const kid of kids) el.appendChild(renderTree(kid, drawing, doc));
    return el;
  },
  Text(props, kids, drawing, doc) {
    const el = doc.createElement("span");
    el.className = "mods-text";
    textStyle(el, props);
    for (const kid of kids) el.appendChild(renderTree(kid, drawing, doc));
    return el;
  },
  Button(props, kids, drawing, doc) {
    const el = doc.createElement("button");
    el.type = "button";
    el.className = `mods-button${props.variant === "primary" ? " is-primary" : ""}`;
    el.textContent = props.label ?? kids.filter((k) => typeof k === "string").join("");
    if (props.hotkey) el.title = `${el.textContent} (${props.hotkey})`;
    if (props.dimColor) el.classList.add("mods-dim");
    if (props.autoFocus) queueMicrotask(() => el.focus?.());
    el.addEventListener("click", () => post(drawing, "press", props.onPress));
    return el;
  },
  Link(props, kids, drawing, doc) {
    const el = doc.createElement("a");
    el.className = "mods-link";
    const href = typeof props.href === "string" && LINKABLE.test(props.href) ? props.href : "";
    el.textContent = props.label ?? (kids.filter((k) => typeof k === "string").join("") || href);
    if (href) el.href = href;
    el.addEventListener("click", (e) => {
      e.preventDefault?.();
      if (props.onLinkPress) post(drawing, "press", props.onLinkPress, { value: href });
      else if (href) (ui?.openLink ?? ((h) => globalThis.window?.open?.(h, "_blank", "noopener")))(href);
    });
    return el;
  },
  Code(props, kids, drawing, doc) {
    const el = doc.createElement("pre");
    el.className = `mods-code${props.format === "diff" ? " is-diff" : ""}`;
    el.textContent = props.source ?? kids.filter((k) => typeof k === "string").join("");
    if (props.language) el.dataset.language = props.language;
    return el;
  },
  Markdown(props, kids, drawing, doc) {
    // Through the transcript's own renderer, which escapes the text before
    // it reads any mark; plain text where the app gave none. Its links
    // (`a[data-href]`) open through the app, or go to the mod's
    // `onLinkPress`; `pressableLinks: false` leaves them text.
    const el = doc.createElement("div");
    el.className = "mods-markdown";
    const source = props.source ?? kids.filter((k) => typeof k === "string").join("");
    if (ui?.markdown) {
      el.appendChild(ui.markdown(source));
    } else {
      el.textContent = source;
    }
    el.addEventListener("click", (e) => {
      const a = e.target?.closest?.("a[data-href]");
      if (!a) return;
      // The transcript's own link handler stays out of it: this element
      // says what its links do.
      e.preventDefault?.();
      e.stopPropagation?.();
      const href = a.dataset.href;
      if (props.pressableLinks === false || !LINKABLE.test(href ?? "")) return;
      if (props.onLinkPress) post(drawing, "press", props.onLinkPress, { value: href });
      else (ui?.openLink ?? ((h) => globalThis.window?.open?.(h, "_blank", "noopener")))(href);
    });
    return el;
  },
  Input(props, kids, drawing, doc) {
    const wrap = doc.createElement("label");
    wrap.className = "mods-input";
    if (props.label) {
      const label = doc.createElement("span");
      label.className = "mods-field-label";
      label.textContent = props.label;
      wrap.appendChild(label);
    }
    const input = doc.createElement("input");
    input.type = "text";
    input.className = "mods-field";
    input.value = props.value ?? "";
    if (props.placeholder) input.placeholder = props.placeholder;
    if (props.autoFocus) queueMicrotask(() => input.focus?.());
    input.addEventListener("change", () => post(drawing, "input", props.onInput, { value: input.value, kind: "change" }));
    input.addEventListener("keydown", (e) => {
      // A submit runs only an `onSubmit`, as the server holds it.
      if (e.key === "Enter" && props.onSubmit) post(drawing, "input", props.onSubmit, { value: input.value, kind: "submit" });
    });
    wrap.appendChild(input);
    return wrap;
  },
  Select(props, kids, drawing, doc) {
    const wrap = doc.createElement("label");
    wrap.className = "mods-select";
    if (props.label) {
      const label = doc.createElement("span");
      label.className = "mods-field-label";
      label.textContent = props.label;
      wrap.appendChild(label);
    }
    const select = doc.createElement("select");
    select.className = "mods-field";
    for (const option of props.options ?? []) {
      const o = doc.createElement("option");
      o.value = option.value;
      o.textContent = option.label;
      if (option.value === props.value) o.selected = true;
      select.appendChild(o);
    }
    select.addEventListener("change", () => post(drawing, "select", props.onSelect, { value: select.value }));
    wrap.appendChild(select);
    return wrap;
  },
};

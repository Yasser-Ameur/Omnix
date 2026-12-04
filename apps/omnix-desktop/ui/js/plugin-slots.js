// The nodes a plugin's slots draw (docs/omnix.md 4.17):
// a sidebar section, a sidebar tab, a right-column pane and a row of action buttons for the
// header or the composer. plugins.js owns
// which plugins are live and where each slot is mounted; this file only
// builds one plugin's node for one slot, from the descriptor its main
// frame sent, which is data: titles and labels are drawn as text, and the
// plugin's own drawing happens in a frame plugins.js makes. Every node
// carries data-plugin and data-plugin-slot.

// `plugin` is {id, name, descriptor, icon(file) -> Promise<url|null>,
// frame(slot, body, onLost) -> Promise<error|null>, run(slot, index, label) ->
// Promise<{error}>}; `panel` is rightcol.js's panel builder, for a pane.
// A tab's label: at most 24 characters, and never one
// that reads as the core's own Sessions tab; null leaves the plugin's name.
export function tabTitle(title) {
  if (typeof title !== "string") return null;
  const cut = [...title.trim()].slice(0, 24).join("");
  // Compared folded, so a zero-width or a compatibility character cannot
  // pass for the core's own word.
  return cut && cut.normalize("NFKC").replace(/\p{Cf}/gu, "").toLowerCase() !== "sessions" ? cut : null;
}

export function slotNode(slot, plugin, panel) {
  const { descriptor } = plugin;
  if (slot === "sidebar" && descriptor.sidebar) return section(plugin, descriptor.sidebar);
  if (slot === "tab" && descriptor.tab) return tab(plugin, descriptor.tab);
  if (slot === "pane" && descriptor.pane && panel) return pane(plugin, descriptor.pane, panel);
  if (slot === "header") return actions("header", plugin, descriptor.headerActions);
  if (slot === "composer") return actions("composer", plugin, descriptor.composerActions);
  if (slot === "chat-empty" && descriptor.chatEmpty) return chatSlot(slot, plugin, descriptor.chatEmpty);
  if (slot === "chat-end" && descriptor.chatEnd) return chatSlot(slot, plugin, descriptor.chatEnd);
  return null;
}

// A chat slot (the plugin's frame alone, no title) in the
// transcript of the session on screen.
function chatSlot(slot, plugin, { error }) {
  const el = tag(document.createElement("div"), slot, plugin);
  el.className = "plugin-chat-slot";
  const body = document.createElement("div");
  body.className = "plugin-frame-host";
  el.append(body);
  draw(body, plugin, slot, "section", error);
  return el;
}

function tag(el, slot, plugin) {
  el.dataset.plugin = plugin.id;
  el.dataset.pluginSlot = slot;
  return el;
}

// A section under the project groups: a quiet 12px title in --ink-2
// (.plugin-section-title), then the plugin's frame.
function section(plugin, { title, error }) {
  const el = tag(document.createElement("section"), "sidebar", plugin);
  el.className = "plugin-section";
  const head = document.createElement("h3");
  head.className = "plugin-section-title";
  head.textContent = title ?? plugin.name;
  const body = document.createElement("div");
  body.className = "plugin-section-body plugin-frame-host";
  el.append(head, body);
  draw(body, plugin, "sidebar", "section", error);
  return el;
}

// A tab beside Sessions atop the sidebar (after Hermes's
// left-zone pane tabs): the frame alone, which fills the sidebar's body
// while the tab is chosen. Its title, else the plugin's name, is the
// strip's label (`data-tab-title`), which sidebar.js draws; the id is
// what that tab's `aria-controls` names.
function tab(plugin, { title, error }) {
  const el = tag(document.createElement("section"), "tab", plugin);
  el.className = "plugin-tab";
  el.id = `plugin-tab-${plugin.id}`;
  // The title describe() checked with `tabTitle` (above), else the name
  // under the same rule, else the id, which is never `sessions`.
  el.dataset.tabTitle = title ?? tabTitle(plugin.name) ?? plugin.id;
  const body = document.createElement("div");
  body.className = "plugin-tab-body plugin-frame-host";
  el.append(body);
  draw(body, plugin, "tab", "tab", error);
  return el;
}

// A panel in the right column, built by the column's own `panel` so it
// has the same card, expand and close; the column wires its close. The
// no-op onExpand only asks for the expand button, as the core panels'
// does: panel() toggles .panel-expanded itself and the pane needs no call.
function pane(plugin, { title, error }, panel) {
  const { el, body } = panel(title ?? plugin.name, { onExpand: () => {} });
  tag(el, "pane", plugin);
  el.classList.add("plugin-pane");
  body.classList.add("plugin-frame-host");
  draw(body, plugin, "pane", "pane", error);
  return el;
}

// `noun` is the slot's word, "section", "tab" or "pane", for the failed row; an
// `error` the descriptor already carries draws that row with no frame.
// A frame the host drops after it drew (it left its page) shows the same
// row with that reason.
async function draw(body, plugin, slot, noun, error) {
  const fail = (reason) => body.replaceChildren(failed(`This ${noun} failed to draw: ${reason}`));
  const failure = error ?? (await plugin.frame(slot, body, fail));
  if (failure) fail(failure);
}

export function failed(text) {
  const p = document.createElement("p");
  p.className = "plugin-failed";
  p.textContent = text;
  return p;
}

// One button per action. The label is always in the button, for screen
// readers and as the fallback; once an icon resolves it is drawn as a mask
// in the ink around it and the label is hidden. Null when there is none.
function actions(slot, plugin, list) {
  if (list.length === 0) return null;
  const el = tag(document.createElement("span"), slot, plugin);
  el.className = "plugin-actions";
  for (const action of list) {
    const label = action.label ?? plugin.name;
    const button = document.createElement("button");
    button.type = "button";
    button.className = slot === "header" ? "icon-button header-icon plugin-action" : "icon-button plugin-action";
    button.setAttribute("aria-label", label);
    button.title = label;
    const text = document.createElement("span");
    text.className = "plugin-action-label";
    text.textContent = label;
    button.appendChild(text);
    plugin.icon(action.icon).then((url) => {
      if (!url) return;
      button.prepend(maskIcon(url, "plugin-action-icon"));
      button.classList.add("has-icon");
    });
    button.addEventListener("click", () => plugin.run(slot, action.index, label));
    el.appendChild(button);
  }
  return el;
}

// A bundle's icon as a mask, not an <img>: the glyph then takes the ink
// around it in both themes, as a currentColor SVG inside an <img> never
// can. Without a URL it holds its place blank.
export function maskIcon(url, className) {
  const icon = document.createElement("span");
  icon.className = className;
  icon.setAttribute("aria-hidden", "true");
  if (url) {
    icon.style.maskImage = `url("${url}")`;
    icon.style.webkitMaskImage = `url("${url}")`;
  } else {
    icon.style.visibility = "hidden";
  }
  return icon;
}

// Settings > Mods (docs/omnix.md 4.18): every mod the server
// knows, one card each with its name and version, its scope (from a
// `--mod-dir`, the project's or the user's), whether it is on and loaded,
// the reason it did not load, and Enable or Disable and Reload. Every value
// comes from `GET /mods`; the pane is drawn again after each action.

import * as api from "./api.js";
import { reasonOf } from "./rename.js";
import { button, note } from "./settings-panes.js";

const SCOPES = { dev: "Development folder", project: "Project", user: "User" };

const INTRO =
  "Mods are Claude Code's function hook modules, run by the server on its own runtime. A development folder reloads when a file changes; a project's mods load once you trust them.";

export function stateText(mod) {
  if (!mod?.enabled) return "Off";
  if (mod.loaded) return "On";
  if (mod.error) return "Failed to load";
  return "On, not loaded";
}

// Why a mod did not load, without its name and the "did not load" the
// state line already says.
export function whyText(mod) {
  const name = typeof mod?.name === "string" ? mod.name : "";
  let why = String(mod?.error ?? "");
  if (name && why.startsWith(`${name}: `)) why = why.slice(name.length + 2);
  return why.replace(/^did not load: /, "");
}

export async function renderMods(el) {
  el.appendChild(note(INTRO));
  const list = el.ownerDocument.createElement("div");
  list.className = "mods-list";
  el.appendChild(list);
  await draw(list);
}

async function draw(list, said = null) {
  const doc = list.ownerDocument;
  let answer;
  try {
    answer = await api.modsList();
  } catch (err) {
    list.replaceChildren(note(`The mods did not load: ${reasonOf(err)}`, true));
    return;
  }
  const parts = [];
  if (said) parts.push(note(said.text, said.error));
  const mods = Array.isArray(answer?.mods) ? answer.mods : [];
  if (!mods.length) parts.push(note("No mod is loaded. Start the server with --mod-dir, put one in ~/.omnix/mods, or put one in a project's .claude/mods and trust it there."));
  for (const mod of mods) parts.push(card(doc, mod, list));
  list.replaceChildren(...parts);
}

function card(doc, mod, list) {
  const name = typeof mod?.name === "string" ? mod.name : "";
  const el = doc.createElement("section");
  el.className = "settings-card mods-card";
  el.dataset.mod = name;
  const head = doc.createElement("div");
  head.className = "settings-card-head";
  const title = doc.createElement("span");
  title.className = "settings-card-title settings-card-name";
  title.textContent = mod.version ? `${name} ${mod.version}` : name;
  const scope = doc.createElement("span");
  scope.className = "mcp-scope mods-scope";
  scope.textContent = SCOPES[mod.scope] ?? mod.scope ?? "";
  head.append(title, scope);
  el.appendChild(head);
  if (mod.description) el.appendChild(note(mod.description));
  const status = note(stateText(mod));
  status.classList.add("mods-state");
  if (mod.enabled && !mod.loaded && mod.error) status.classList.add("is-failed");
  el.appendChild(status);
  if (mod.error) el.appendChild(note(whyText(mod), true));
  const counts = [];
  if (mod.commands?.length) counts.push(`${mod.commands.length} ${mod.commands.length === 1 ? "command" : "commands"}`);
  if (mod.tools?.length) counts.push(`${mod.tools.length} ${mod.tools.length === 1 ? "tool" : "tools"}`);
  if (counts.length) el.appendChild(note(counts.join(", ")));
  const actions = doc.createElement("div");
  actions.className = "settings-card-actions";
  const act = (label, said, run) => {
    const b = button(label, async () => {
      b.disabled = true;
      try {
        await run();
        await draw(list, { text: `${said} ${name}.` });
      } catch (err) {
        await draw(list, { text: `${name}: ${reasonOf(err)}`, error: true });
      }
    });
    return b;
  };
  actions.append(
    mod.enabled
      ? act("Disable", "Disabled", () => api.modsToggle(name, false))
      : act("Enable", "Enabled", () => api.modsToggle(name, true)),
    act("Reload", "Reloaded", () => api.modsReload(name)),
  );
  el.appendChild(actions);
  return el;
}

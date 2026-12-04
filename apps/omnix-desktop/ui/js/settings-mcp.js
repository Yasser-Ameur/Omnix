// Settings > MCP servers (docs/omnix.md 4.10):
// the MCP servers Omnix's own loop reaches from the open session's folder
// (the server's own folder with none open), one card each with its name,
// a scope badge, its transport, its state in words with the reason, and
// its tool count; Reconnect for a server that can start, Approve for a
// project server waiting for the user. Approving trusts the folder's
// `.mcp.json` servers at their hash, all of them at once, as a project's
// hooks are trusted. Every value comes from the server; nothing is shown
// as JSON. The pane is drawn again after each action; it does not follow
// `mcp.status` on its own.

import * as api from "./api.js";
import { reasonOf } from "./rename.js";

const STATES = {
  connecting: "Starting",
  idle: "Idle, closed after 10 minutes unused; the next call starts it",
  connected: "Connected",
  needs_auth: "Needs authentication",
  failed: "Failed",
  pending_approval: "Waiting for your approval",
  disabled: "Disabled",
  unsupported: "Not supported",
};

const SCOPES = { user: "User", project: "Project", local: "Local" };

const TRANSPORTS = { stdio: "stdio", http: "HTTP" };

// The state line: its words, and the tool count of a connected server or
// of an idle one: a pool closed idle keeps offering its
// tools, and a forgotten folder's row carries the count its server had,
// none for a server added or changed since, which reads its words alone.
export function stateText(server) {
  const words = STATES[server?.state] ?? "Unknown state";
  if (server?.state !== "connected" && server?.state !== "idle") return words;
  if (!Number.isInteger(server.tools)) return words;
  const n = server.tools;
  return `${words}, ${n} ${n === 1 ? "tool" : "tools"}`;
}

// The transport in words: `stdio`, `HTTP`, or the unsupported type as the
// file names it.
export function transportText(server) {
  const t = typeof server?.transport === "string" ? server.transport : "";
  return TRANSPORTS[t] ?? (t || "unknown transport");
}

// Which actions a server offers: Approve for a project server waiting for
// the user, Reconnect for one that can start.
export function actionsFor(server) {
  const out = [];
  if (server?.state === "pending_approval" && server?.scope === "project") out.push("approve");
  if (["connected", "failed", "needs_auth", "idle"].includes(server?.state)) out.push("reconnect");
  return out;
}

const INTRO =
  "MCP servers run as you, outside the session's sandbox, with your own access to files and the network. " +
  "Omnix does not support OAuth yet, so a server that needs a sign in reads Needs authentication.";

export async function renderMcp(el, ctx) {
  const cwd = ctx?.sessionRow?.cwd ?? null;
  const intro = document.createElement("p");
  intro.className = "settings-note";
  intro.textContent = INTRO;
  el.appendChild(intro);
  const list = document.createElement("div");
  list.className = "mcp-servers";
  el.appendChild(list);
  await draw(list, cwd);
}

async function draw(list, cwd, said = null) {
  let answer;
  try {
    answer = await api.mcpServers(cwd);
  } catch (err) {
    list.replaceChildren(line(`The MCP servers did not load: ${reasonOf(err)}`, true));
    return;
  }
  const parts = [];
  if (answer?.cwd) parts.push(row("Folder", answer.cwd));
  for (const error of answer?.errors ?? []) {
    if (typeof error === "string") parts.push(line(`Refused, so none of its servers start: ${error}`, true));
  }
  if (said) parts.push(line(said.text, said.error));
  const servers = Array.isArray(answer?.servers) ? answer.servers : [];
  if (!servers.length) parts.push(line("No MCP server is configured for this folder."));
  for (const server of servers) parts.push(serverCard(server, list, cwd));
  list.replaceChildren(...parts);
}

function serverCard(server, list, cwd) {
  const name = typeof server?.name === "string" ? server.name : "";
  const card = document.createElement("section");
  card.className = "settings-card mcp-server";
  card.dataset.server = name;
  const head = document.createElement("div");
  head.className = "settings-card-head";
  const title = document.createElement("span");
  title.className = "settings-card-title settings-card-name";
  const nameEl = document.createElement("span");
  nameEl.className = "mcp-server-name";
  nameEl.textContent = name;
  const badge = document.createElement("span");
  badge.className = "mcp-scope";
  badge.textContent = SCOPES[server?.scope] ?? "Unknown scope";
  title.append(nameEl, badge);
  const transport = document.createElement("span");
  transport.className = "mcp-transport";
  transport.textContent = transportText(server);
  head.append(title, transport);
  card.appendChild(head);
  const state = row("State", stateText(server));
  state.classList.add("mcp-state");
  state.dataset.state = typeof server?.state === "string" ? server.state : "";
  card.appendChild(state);
  if (typeof server?.reason === "string" && server.reason) {
    const bad = ["failed", "needs_auth"].includes(server.state);
    card.appendChild(line(server.reason, bad));
  }
  const actions = actionsFor(server);
  // Said before the click: approving is for the whole folder.
  if (actions.includes("approve")) {
    card.appendChild(
      line(
        "Approving trusts every server in this folder's .mcp.json, not only this one, " +
          "and lets their remote addresses and headers read the variables [tools] mcp_env_allow lists.",
      ),
    );
  }
  if (actions.length) {
    const bar = document.createElement("div");
    bar.className = "settings-actions";
    for (const action of actions) {
      const label = action === "approve" ? "Approve this folder's servers" : "Reconnect";
      const b = document.createElement("button");
      b.type = "button";
      b.className = "dialog-button";
      b.textContent = label;
      b.setAttribute("aria-label", action === "approve" ? `${label} (${name})` : `${label} ${name}`);
      b.addEventListener("click", () => act(b, action, name, list, cwd));
      bar.appendChild(b);
    }
    card.appendChild(bar);
  }
  return card;
}

// One action, the button busy but still focusable (aria-disabled, as the
// host's switch does), then the list drawn again with what it did.
async function act(button, action, name, list, cwd) {
  if (button.getAttribute("aria-busy") === "true") return;
  button.setAttribute("aria-busy", "true");
  button.setAttribute("aria-disabled", "true");
  let said;
  try {
    const status =
      action === "approve" ? await api.mcpApprove(name, cwd) : await api.mcpReconnect(name, cwd);
    const verb = action === "approve" ? "Approved" : "Reconnected";
    said = { text: `${verb} ${name}: ${stateText(status)}.`, error: status?.state !== "connected" };
  } catch (err) {
    said = { text: `${name}: ${reasonOf(err)}`, error: true };
  }
  await draw(list, cwd, said);
}

function row(label, value) {
  const r = document.createElement("div");
  r.className = "settings-display-row";
  const l = document.createElement("span");
  l.className = "row-label";
  l.textContent = label;
  const v = document.createElement("span");
  v.className = "row-value";
  v.textContent = value;
  r.append(l, v);
  return r;
}

function line(text, error = false) {
  const p = document.createElement("p");
  p.className = error ? "settings-note is-error" : "settings-note";
  p.textContent = text;
  return p;
}

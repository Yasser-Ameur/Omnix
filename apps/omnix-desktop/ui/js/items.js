// Pure readings of log items: the words the transcript,
// the approval card and the account menu draw for them, kept free of the
// DOM so `dev/diff_test.mjs` checks them in node.

// What a `reset` leaves where the dropped partial reply was.
export const RESET_NOTICE = "Reply interrupted, retrying on the next model";

// What a `turn.done` whose `stop.reason` is `crash` adds: a reopen closed
// a turn a dead server left open.
export const CRASH_NOTICE = "Turn ended by a crash.";

// How much of a running command's `tool.delta` text a card keeps: the
// 16 KiB its result is cut to, the newest characters kept.
export const LIVE_CAP = 16 * 1024;

// `text` with `more` appended, cut to its newest `LIVE_CAP` characters.
export function appendLive(text, more) {
  const all = `${text ?? ""}${more ?? ""}`;
  return all.length > LIVE_CAP ? all.slice(all.length - LIVE_CAP) : all;
}

// The account menu's Version row: the server's version and the commit it
// was built from (`GET /health`'s `commit`), `0.2.0 (8e9a9b4)`.
export function versionLabel(health) {
  if (!health?.version) return null;
  return health.commit ? `${health.version} (${health.commit})` : health.version;
}

// How an `error` item reads: `hook` a hook's own line, `settings` a
// settings file the server refused (its message names the file),
// `notice` a background notice (the env scrub naming what it removed),
// all three lines to read that settle nothing; `error` a failed turn.
export function errorShape(data) {
  if (data?.hook) return "hook";
  if (data?.kind === "settings") return "settings";
  if (data?.notice) return "notice";
  return "error";
}

// An `auth` error (an expired CLI login) carries its fix
// on the message's second line; the error line is the first alone. Any
// other error keeps its message whole, with no fix.
export function errorLines(data) {
  const message = String(data?.message ?? "");
  const at = message.indexOf(String.fromCharCode(10));
  if (data?.kind !== "auth" || at < 0) return { message, fix: null };
  return { message: message.slice(0, at), fix: message.slice(at + 1).trim() || null };
}

// A `monitor.event` item's one muted line, in the
// terminal's words (`transcript::monitor_text`): `monitor mon-1: 3 lines:
// <first line>`, `1 line` for one.
export function monitorText(data) {
  const lines = Array.isArray(data?.lines) ? data.lines : [];
  const count = lines.length === 1 ? "1 line" : `${lines.length} lines`;
  return `monitor ${data?.monitor ?? "?"}: ${count}: ${String(lines[0] ?? "")}`;
}

// A `trust.decided` item's one line.
export function trustDecidedText(data) {
  const root = data?.root ?? "this project";
  return data?.trusted ? `Trusted the project hooks in ${root}` : `Did not trust the project hooks in ${root}`;
}

// A `trust` proposal's hooks as rows: event, matcher, what it runs
// (command, url or prompt) and the first 12 characters of its hash.
export function trustHookRows(input) {
  const hooks = Array.isArray(input?.hooks) ? input.hooks : [];
  return hooks.map((h) => ({
    event: String(h.event ?? ""),
    matcher: h.matcher ? String(h.matcher) : "",
    runs: String(h.command ?? h.url ?? h.prompt ?? ""),
    hash: String(h.hash ?? "").slice(0, 12),
  }));
}

function bareName(name) {
  return String(name ?? "").replace(/^mcp__omnix__/, "");
}

// The child agent tools' heading: what the call does to
// the child it names, the MCP bridge's name read as the bare one; null for
// any other tool.
export function agentToolHeading(name) {
  return (
    { agent_wait: "Wait for agent", agent_send: "Message agent", agent_stop: "Stop agent" }[bareName(name)] ?? null
  );
}

// The child a child agent tool's call or result names.
export function agentToolChild(input) {
  return input?.id ?? input?.child_id ?? null;
}

function contentObject(content) {
  if (content && typeof content === "object") return content;
  try {
    const parsed = JSON.parse(String(content ?? ""));
    return parsed && typeof parsed === "object" ? parsed : {};
  } catch {
    return {};
  }
}

// One line for what a child agent tool's result told the parent, `{text,
// error}`: `Agent replied: <first line>`, `Timed out waiting for the
// agent`, `Agent was stopped`, `Message queued`, `Stopped <n> agents`, and
// for an `agent_done` hand back `Agent failed: <error>` (its `is_error`)
// or `Agent stopped` (`aborted`); null for any other tool, and for a plain
// `agent_done`, whose own line already names the reply.
export function agentResultSummary(name, data) {
  const tool = bareName(name);
  if (!["agent_wait", "agent_send", "agent_stop", "agent_done"].includes(tool)) return null;
  const content = contentObject(data?.content);
  if (data?.is_error) {
    const why = content.error ?? String(typeof data.content === "string" ? data.content : "").split("\n")[0];
    return { text: tool === "agent_done" ? `Agent failed: ${why}` : `Error: ${why}`, error: true };
  }
  // A message to a child that ended resumed it.
  if (tool === "agent_send") return { text: content.resumed ? "Agent resumed" : "Message queued", error: false };
  if (tool === "agent_stop") {
    const n = Array.isArray(content.stopped) ? content.stopped.length : 0;
    return { text: `Stopped ${n} ${n === 1 ? "agent" : "agents"}`, error: false };
  }
  if (content.timed_out) return { text: "Timed out waiting for the agent", error: false };
  if (content.aborted) return { text: tool === "agent_done" ? "Agent stopped" : "Agent was stopped", error: false };
  if (tool === "agent_done") return null;
  const first = String(content.text ?? "")
    .split("\n")
    .find((l) => l.trim());
  // A child in a worktree names its branch and
  // files, and a checked answer says so.
  const tail = branchSuffix(content);
  return { text: first ? `Agent replied: ${first.trim()}${tail}` : `Agent replied with nothing${tail}`, error: false };
}

// What a child's result adds after `Agent replied: ...` : ` (branch omnix/x, 2
// files changed)` for a child in a worktree, `answer checked` for one whose
// answer met its schema; empty for neither.
export function branchSuffix(content) {
  const c = content && typeof content === "object" ? content : contentObject(content);
  const parts = [];
  if (typeof c?.branch === "string") {
    const n = Array.isArray(c.changed_files) ? c.changed_files.length : 0;
    parts.push(`branch ${c.branch}, ${n} ${n === 1 ? "file" : "files"} changed`);
  }
  if (c?.output !== undefined && c?.output !== null) parts.push("answer checked");
  return parts.length ? ` (${parts.join("; ")})` : "";
}

// A core slash command typed in full (`/compact`, `/compact now`, a
// trailing space, a second line), `{name, args}`, or null: the composer runs
// it rather than sending it, so a command never reaches the model as text.
export function coreSlashCommand(text, names) {
  const m = /^\s*\/([a-z-]+)(?:\s+([\s\S]*))?$/i.exec(text ?? "");
  if (!m) return null;
  const name = m[1].toLowerCase();
  return names.includes(name) ? { name, args: (m[2] ?? "").trim() } : null;
}

// A `shell` item's fields: the `!` line a client ran in the
// session's terminal and logged through `POST /sessions/{id}/shell`
// (`tui_routes::shell`), `{command, output, exit_code, interrupted?}`, the
// set the terminal's card reads (`tui/transcript.rs`). `state` is `failed`
// for a nonzero code, as the terminal's `Failed (exit N)`, `interrupted`
// for a line stopped before it ended, else `done`; `status` is the card's
// header word.
export function shellFields(data) {
  const exitCode = Number.isInteger(data?.exit_code) ? data.exit_code : null;
  const interrupted = data?.interrupted === true;
  let state = "done";
  let status = exitCode == null ? "No exit code" : `exit ${exitCode}`;
  if (interrupted) {
    state = "interrupted";
    status = "Interrupted";
  } else if (exitCode != null && exitCode !== 0) {
    state = "failed";
    status = `Failed (exit ${exitCode})`;
  }
  return { command: String(data?.command ?? ""), output: String(data?.output ?? ""), exitCode, interrupted, state, status };
}

// A `hook` item's one muted row, in the terminal's words
// (`transcript::hook_row`): `<event> hook <program> <outcome>`, then the
// message's first line. The program is the command, else `agent` for an
// agent hook, else the handler's type.
const HOOK_OUTCOMES = { ok: "ran", blocked: "blocked", error: "failed" };
export function hookRowText(data) {
  const program = data?.command || (data?.agent != null ? "agent" : data?.type) || "";
  const outcome = HOOK_OUTCOMES[data?.outcome] ?? String(data?.outcome ?? "");
  const head = [data?.event ?? "", "hook", program, outcome].filter(Boolean).join(" ");
  const message = String(data?.message ?? "").split("\n")[0].trim();
  return message ? `${head}: ${message}` : head;
}

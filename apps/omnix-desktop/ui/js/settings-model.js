// The words and shapes the Settings page draws,
// kept free of the DOM so `dev/diff_test.mjs` checks them in node.

// The app's own keys use Cmd on macOS and Ctrl elsewhere;
// `isModKey` reads a key event that way and `keyHint` spells a key the same
// way for the title bar's menus and the list below (`Ctrl+N`, `⌘N`).
const IS_MAC = /Mac/.test(globalThis.navigator?.platform ?? "");

export function isModKey(e) {
  return IS_MAC ? e.metaKey && !e.ctrlKey : e.ctrlKey && !e.metaKey;
}

export function keyHint(key, { shift = false } = {}) {
  return IS_MAC ? `${shift ? "⇧" : ""}⌘${key}` : `Ctrl+${shift ? "Shift+" : ""}${key}`;
}

// `aria-keyshortcuts`' spelling of a `keyHint`: `Control+Shift+W`, `Meta+N`.
export function ariaKeys(hint) {
  return hint.replace("⌘", "Meta+").replace("⇧", "Shift+").replace("Ctrl+", "Control+");
}

// The app's own keys, as Settings > Keyboard shortcuts lists them. The
// push to talk key is the user's own (`desktop.json`) and is drawn apart.
export const APP_SHORTCUTS = [
  [keyHint(","), "Open Settings"],
  [keyHint("N"), "Start a session in the current folder"],
  [keyHint("W"), "Close the session on screen (it stays in the sidebar)"],
  [keyHint("W", { shift: true }), "Close the right column"],
  [`${keyHint("1")} to ${keyHint("9")}`, "Pick a sidebar tab, Sessions first, then each plugin's"],
  ["Enter", "Send the message, or steer the running turn"],
  ["Shift+Enter", "A new line in the message"],
  ["Tab", "Queue the message while a turn runs"],
  ["Y", "Allow the call on an approval card"],
  ["A", "Allow the call for the rest of the session"],
  ["N", "Deny the call, with a note"],
  ["Escape", "Close the menu, popover or pane on top"],
  ["F2", "Rename the session the sidebar has focused"],
  ["Shift+F10", "Open the focused session's menu"],
  ["Alt+Left", "Back to the session opened before"],
  ["Alt+Right", "Forward again"],
];

// A key press as the settings file spells a shortcut (`Ctrl+Shift+Space`),
// or null while only modifiers are down or for a plain key with none, which
// would fire whenever that key is typed anywhere.
export function shortcutFromEvent(e) {
  const code = e.code ?? "";
  if (/^(Control|Shift|Alt|Meta|OS)(Left|Right)?$/.test(code) || !code) return null;
  const mods = [];
  if (e.ctrlKey) mods.push("Ctrl");
  if (e.altKey) mods.push("Alt");
  if (e.shiftKey) mods.push("Shift");
  if (e.metaKey) mods.push("Super");
  const key = code.replace(/^Key([A-Z])$/, "$1").replace(/^Digit(\d)$/, "$1");
  if (mods.length === 0 && !/^F\d{1,2}$/.test(key)) return null;
  return [...mods, key].join("+");
}

const PROVIDER_NAMES = {
  anthropic: "Anthropic API",
  openai: "OpenAI API",
  deepseek: "DeepSeek API",
  local: "Local model server",
  claude_code: "Claude Code",
  codex: "Codex",
};

export function providerName(id) {
  return PROVIDER_NAMES[id] ?? id;
}

// One provider's state line from its `GET /doctor` row.
export function providerStatus(row) {
  const routed = row.registered ? "routed" : "not routed";
  if (row.kind === "plan") {
    if (!row.binary) return "Not set up";
    return `${row.logged_in ? "Logged in" : "Not logged in"}, ${routed}`;
  }
  if (row.kind === "local") return `No key needed, ${routed}`;
  return `Key ${row.key === "present" ? "stored" : "missing"}, ${routed}`;
}

// What `POST /setup/key` answered, in one line.
export function keyStoredText(answer) {
  return answer?.registered
    ? "Stored in the OS keyring."
    : "Stored in the OS keyring. Omnix routes through it from its next start.";
}

// The dictation engine's state lines from `GET /doctor`'s `dictation`.
export function dictationRows(d) {
  const engine = { whisper_server: "Whisper server", openai: "OpenAI", none: "Off" }[d?.engine] ?? d?.engine ?? "Off";
  const endpoint = d?.reachable == null ? "n/a" : d.reachable ? "reachable" : "not reachable";
  const sidecar = d?.sidecar?.binary
    ? `installed (${d.sidecar.build ?? "unknown build"}), models ${d.sidecar.models?.length ? d.sidecar.models.join(", ") : "none"}`
    : "not installed";
  const last = d?.last ? `${Number(d.last.seconds).toFixed(2)} s at ${d.last.at}` : "none yet";
  return [
    ["Engine", engine],
    ["Endpoint", endpoint],
    ["whisper.cpp sidecar", sidecar],
    ["Last transcription", last],
  ];
}

// `flag`: the file `omnix serve --settings` named.
const SCOPES = { user: "User", project: "Project", local: "Local", flag: "Command line", managed: "Managed" };

export function scopeName(scope) {
  return SCOPES[scope] ?? scope;
}

// One settings level's permission rows, `[label, value]`.
export function permissionRows(level) {
  const p = level?.permissions ?? {};
  const list = (xs) => (xs?.length ? xs.join(", ") : "none");
  return [
    ["Default mode", p.defaultMode ?? "not set"],
    ["Allow", list(p.allow)],
    ["Ask", list(p.ask)],
    ["Deny", list(p.deny)],
    ["Additional directories", list(p.additionalDirectories)],
  ];
}

// Whether a level's hooks run, held or are off, in words.
export function hookState(level, settings) {
  if (!level?.hooks?.length) return "no hooks";
  if (level.runs) return "run";
  if (settings?.disable_all_hooks) return "off, every hook is disabled";
  if (settings?.allow_managed_hooks_only && level.scope !== "managed") return "off, managed hooks only";
  if (level.scope === "project" || level.scope === "local") return "held until trusted";
  return "off";
}

// One hook as a row: `PreToolUse Bash`, then what it runs.
export function hookRow(hook) {
  const when = hook.matcher ? `${hook.event} ${hook.matcher}` : hook.event;
  return [when, hook.command ?? hook.url ?? hook.prompt ?? hook.type];
}

// The per session usage table's rows from the session rows, dearest first,
// and the total.
export function usageTable(rows) {
  const list = (rows ?? []).map((r) => ({
    id: r.id,
    title: r.title || r.capability || r.id,
    model: r.model ?? "",
    tokens: r.tokens ?? 0,
    cost: r.cost_usd ?? 0,
  }));
  list.sort((a, b) => b.cost - a.cost || b.tokens - a.tokens);
  const total = list.reduce((sum, r) => sum + r.cost, 0);
  return { rows: list, total };
}

export function costText(usd) {
  return `$${Number(usd ?? 0).toFixed(4)}`;
}

// A trust store entry's date, from its unix seconds.
export function trustedAt(at) {
  return typeof at === "number" ? new Date(at * 1000).toISOString().slice(0, 10) : "";
}

// A line that starts a Markdown block, so a wrapped paragraph or list item
// ends before it.
function startsBlock(line) {
  return /^(#{1,6}\s|```|>|\s*[-*]\s|\s*\d+[.)]\s|\|)/.test(line) || /^(-{3,}|\*{3,}|_{3,})\s*$/.test(line.trim());
}

// A doc's hard wrapped lines joined back into their paragraphs and list
// items, as a Markdown reader reads them; code fences and tables keep
// their lines. The transcript's renderer keeps a chat reply's line breaks,
// which a docs file's 76 column wrap is not.
export function unwrapMarkdown(text) {
  const out = [];
  let fenced = false;
  for (const line of text.split("\n")) {
    if (line.trim().startsWith("```")) fenced = !fenced;
    const prev = out[out.length - 1];
    const joins =
      !fenced &&
      prev != null &&
      prev.trim() !== "" &&
      line.trim() !== "" &&
      !startsBlock(line) &&
      !/^(#{1,6}\s|```|\|)/.test(prev) &&
      !prev.trim().startsWith("```");
    if (joins) out[out.length - 1] = `${prev} ${line.trim()}`;
    else out.push(line);
  }
  return out.join("\n");
}

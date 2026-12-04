// Composer (Claude, spec section 5): a diff bar above it when the session
// has files changed, the input field with an attachment strip (hidden until
// a file is pasted, dropped or picked), a bottom row with + on the left, mic
// with a chevron, the permission mode label, and on the right the model name
// with effort and a chevron plus the send control as Codex's filled accent
// disc (a waveform glyph when dictation is armed, an arrow otherwise).
//
// The bar's project name, a Create PR split button
// that only ever fills the composer text (it never pushes or calls GitHub),
// a slash command menu, a separate effort chip and an inline context usage
// ring fed by status.js over a CustomEvent bus (the same pattern the
// background tasks chip already used, since app.js wires each region up on
// its own and neither is constructed before the other).

import { markElement } from "./marks.js";
import { clearSlot, isTauriApp, pickFiles, setSlot, slots as fetchSlots } from "./api.js";
import { mountPluginSlot, pluginSlashCommands } from "./plugins.js";
import { modSlashRows } from "./mods.js";
import { coreSlashCommand } from "./items.js";
import { waitText } from "./sidebar-state.js";
import { frecent, historyRow, loadHistory, rememberPrompt } from "./prompt-history.js";

// The server's own limits (`apps/omnix/src/serve.rs`, docs/omnix.md 4.10's
// "Attachments"), checked here first so a refusal shows in the strip before
// any upload; the server still checks every one of them again.
const MAX_ATTACHMENTS = 5;
const MAX_ATTACHMENT_BYTES = 10 * 1024 * 1024;
const IMAGE_TYPES = {
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  webp: "image/webp",
};
const TEXT_EXTENSIONS = new Set(
  (
    "txt md json jsonl toml yaml yml csv log ini cfg xml html css rs py js mjs cjs ts tsx jsx " +
    "go java kt c h cc cpp hpp cs rb php swift dart lua sh ps1 bat sql"
  ).split(" "),
);

function extensionOf(name) {
  const dot = name.lastIndexOf(".");
  return dot > 0 ? name.slice(dot + 1).toLowerCase() : "";
}

// The type a file goes up as: the browser's own when it named an accepted
// one, else the image type its extension implies, else "" and the server's
// extension rule decides whether it reads as text.
export function attachmentMime(name, given) {
  if (given && (Object.values(IMAGE_TYPES).includes(given) || given.startsWith("text/") || given === "application/json")) {
    return given;
  }
  return IMAGE_TYPES[extensionOf(name)] ?? "";
}

// Why a file cannot be attached, or null when it can.
export function attachmentRefusal(name, mime, bytes, count) {
  if (count >= MAX_ATTACHMENTS) return `at most ${MAX_ATTACHMENTS} files per message`;
  if (bytes > MAX_ATTACHMENT_BYTES) return "over the 10 MB limit";
  const accepted =
    mime.startsWith("image/") || mime.startsWith("text/") || mime === "application/json" || TEXT_EXTENSIONS.has(extensionOf(name));
  return accepted ? null : "only png, jpeg, gif and webp images or text files";
}

// `/slot`'s arguments, as the terminal's `parse_slot`
// reads them (the shared `tui/slot_cases.json`): `{verb: "list"}`, `{verb:
// "get", n}`, `{verb: "set", n, text}` (the text may run on to the lines
// below), `{verb: "clear", n}`, else `{error}`, the usage line.
export const SLOT_USAGE = "/slot [n] [set <text>|clear], n from 1 to 10";

// Whitespace is ASCII's alone, Rust's `is_ascii_whitespace` (space, tab,
// newline, form feed, carriage return; no vertical tab), so U+0085 and
// U+FEFF are part of a word in both clients.
const asciiTrim = (t) => t.replace(/^[ \t\n\f\r]+|[ \t\n\f\r]+$/g, "");

export function parseSlot(args) {
  const arg = asciiTrim(args ?? "");
  if (!arg) return { verb: "list" };
  const [, num, rest = ""] = /^([^ \t\n\f\r]+)[ \t\n\f\r]*([\s\S]*)$/.exec(arg);
  // Digits with no leading zero, as the route takes them.
  const n = /^[1-9]\d*$/.test(num) ? Number(num) : 0;
  if (n < 1 || n > 10) return { error: SLOT_USAGE };
  const [, verb, rawText = ""] = /^([^ \t\n\f\r]*)[ \t\n\f\r]*([\s\S]*)$/.exec(rest);
  const text = asciiTrim(rawText);
  if (verb === "") return { verb: "get", n };
  if (verb === "clear" && !text) return { verb: "clear", n };
  if (verb === "set" && text) return { verb: "set", n, text };
  return { error: SLOT_USAGE };
}

// A slot's row in the menu: `<n>  <first line, cut to 60>` or `<n>  <empty>`.
export function slotLabel(slot) {
  const line = (slot.text ?? "").split("\n")[0].trim();
  const chars = [...line];
  const cut = chars.length > 60 ? `${chars.slice(0, 60).join("")}\u2026` : line;
  return `${slot.n}  ${slot.text ? cut : "<empty>"}`;
}

export function sizeLabel(bytes) {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

// The plugins' "/" commands in the menu's own row shape; a name
// a core command has stays the core's. The plugin's name ends the
// description, so two plugins' rows of one name can be told apart.
function pluginSlashRows() {
  return pluginSlashCommands()
    .filter((c) => !SLASH_COMMANDS.some((core) => core.name === c.name))
    .map((c) => ({
      name: c.name,
      desc: c.description ? `${c.description} (${c.pluginName})` : `(${c.pluginName})`,
      plugin: c.plugin,
      run: (_self, args) => c.run(args),
    }));
}

// The slash menu's own command list, a popover of the commands the client
// supports. No command list exists anywhere else in this
// codebase and docs/omnix.md 4.10 names
// none, so this is scoped to the actions the composer can carry
// out entirely on its own, through callbacks or controls this module
// already owns; a server-defined command list would be a change to the server's
// contract, not a UI restyle. `enabled(self)` is optional, checked fresh on
// every keystroke so a row disables the moment it stops applying (Stop
// while nothing is running).
const SLASH_COMMANDS = [
  {
    name: "clear",
    desc: "Clear the message",
    run: (self) => {
      self.input.value = "";
    },
  },
  {
    name: "model",
    desc: "Choose a model and effort, or /model <id> [effort]",
    // With arguments it sets the picker's model and effort.
    run: (self, args) => (args
      ? (self.cb.onModelArgs ?? (() => {}))(args)
      : (self.cb.onOpenModelPicker ?? (() => {}))(self.modelEl)),
  },
  {
    name: "stop",
    desc: "Stop the running turn",
    enabled: (self) => !self.stop.hidden,
    run: (self) => (self.cb.onAbort ?? (() => {}))(),
  },
  // The server compacts the transcript now (`POST
  // /sessions/{id}/compact`), never while a turn runs.
  {
    name: "compact",
    desc: "Compact the conversation now",
    enabled: (self) => self.stop.hidden,
    run: (self) => (self.cb.onCompact ?? (() => {}))(),
  },
  // Every other command the terminal client
  // handles is the desktop's too, run here or refused with a notice, so a
  // `/word` either client knows never reaches the model as text.
  {
    name: "undo",
    desc: "Undo the files the last turn changed",
    enabled: (self) => self.stop.hidden,
    run: (self) => (self.cb.onUndo ?? (() => {}))(false),
  },
  {
    name: "redo",
    desc: "Put back the files the last undo restored",
    enabled: (self) => self.stop.hidden,
    run: (self) => (self.cb.onUndo ?? (() => {}))(true),
  },
  // `/status` names the session's sandbox and how much of
  // it is enforced, as the terminal's does.
  {
    name: "status",
    desc: "Show the session's sandbox",
    run: (self) => (self.cb.onStatus ?? (() => {}))(),
  },
  // `/sandbox <mode>` switches the session's sandbox, as
  // the terminal's does; `unconfined` asks first.
  // `/mcp` opens Settings > MCP servers, the terminal's
  // `/mcp` table as a pane.
  {
    name: "mcp",
    desc: "Show the MCP servers and their state",
    run: (self) => (self.cb.onOpenSettings ?? (() => {}))("MCP servers"),
  },
  {
    name: "sandbox",
    desc: "Switch the sandbox: read-only, workspace-write or unconfined",
    run: (self, args) => (self.cb.onSandbox ?? (() => {}))(args),
  },
  {
    name: "fork",
    desc: "Fork this session, or before your nth last message",
    run: (self, args) => (self.cb.onFork ?? (() => {}))(args),
  },
  // The session's goal and loops, a best of N
  // and a worktree's apply, each a server call (`goals.js`).
  {
    name: "new",
    desc: "A new session here, --worktree for its own worktree",
    run: (self, args) => (self.cb.onTrack ?? (() => {}))("new", args),
  },
  {
    name: "goal",
    desc: "Set the session's goal, or /goal stop",
    run: (self, args) => (self.cb.onTrack ?? (() => {}))("goal", args),
  },
  {
    name: "loop",
    desc: "Run a prompt on an interval: /loop 5m <prompt>",
    run: (self, args) => (self.cb.onTrack ?? (() => {}))("loop", args),
  },
  {
    name: "best-of",
    desc: "Run the last message n ways in worktrees and compare",
    run: (self, args) => (self.cb.onTrack ?? (() => {}))("best-of", args),
  },
  {
    name: "apply",
    desc: "Apply this worktree session onto its base",
    enabled: (self) => self.stop.hidden,
    run: (self, args) => (self.cb.onTrack ?? (() => {}))("apply", args),
  },
  {
    name: "route",
    desc: "Choose a model and effort",
    run: (self) => (self.cb.onOpenModelPicker ?? (() => {}))(self.modelEl),
  },
  {
    name: "resume",
    desc: "Open a session by id",
    run: (self, args) => (self.cb.onResume ?? (() => {}))(args),
  },
  {
    name: "sessions",
    desc: "Where the sessions are",
    run: (self) => self.notice("The sessions are listed in the sidebar"),
  },
  // The terminal's session commands, on the sidebar's
  // search box, the session's flags, its Usage table and the wait.
  {
    name: "search",
    desc: "Find words in every session",
    run: (self, args) => (self.cb.onSearch ?? (() => {}))(args),
  },
  {
    name: "archive",
    desc: "Archive this session",
    run: (self) => (self.cb.onSetFlag ?? (() => {}))("archive"),
  },
  {
    name: "unarchive",
    desc: "Bring this session back to the list",
    run: (self) => (self.cb.onSetFlag ?? (() => {}))("unarchive"),
  },
  {
    name: "pin",
    desc: "Pin this session first in its project",
    run: (self) => (self.cb.onSetFlag ?? (() => {}))("pin"),
  },
  {
    name: "unpin",
    desc: "Unpin this session",
    run: (self) => (self.cb.onSetFlag ?? (() => {}))("unpin"),
  },
  {
    name: "usage",
    desc: "This session's usage by model, skill, agent and server",
    run: (self) => (self.cb.onUsage ?? (() => {}))(),
  },
  {
    name: "continue",
    desc: "Try now instead of waiting for a usage limit",
    enabled: (self) => !self.waitEl.hidden,
    run: (self) => (self.cb.onContinue ?? (() => {}))(),
  },
  // The terminal's `/mode`, `/rewind` and `/copy` (their rows span lines in
  // slash.rs, so a line by line scan of that file does not list them).
  {
    name: "mode",
    desc: "Set the next turn's mode",
    run: (self, args) => (self.cb.onMode ?? (() => {}))(args),
  },
  {
    name: "rewind",
    desc: "Fork from before your nth last message",
    enabled: (self) => self.stop.hidden,
    run: (self, args) => (self.cb.onRewind ?? (() => {}))(args),
  },
  {
    name: "copy",
    desc: "Copy the last reply, or the nth",
    run: (self, args) => (self.cb.onCopy ?? (() => {}))(args),
  },
  // The terminal's `/history`, `/effort` and `/notify`.
  {
    name: "history",
    desc: "Pick a past prompt, most used first",
    run: (self) => self.openHistory(),
  },
  // The ten slots the server keeps for both clients.
  {
    name: "slot",
    desc: "Ten saved prompts: /slot [n] [set <text>|clear]",
    run: (self, args) => self.runSlot(args),
  },
  {
    name: "effort",
    desc: "The next turn's effort: /effort <level>",
    run: (self, args) => (self.cb.onEffort ?? (() => {}))(args),
  },
  // The next turn's mode in the server's words, and the
  // presets, the model picker's first rows.
  {
    name: "permissions",
    desc: "The next turn's mode: /permissions <mode>",
    run: (self, args) => (self.cb.onPermissions ?? (() => {}))(args),
  },
  {
    name: "preset",
    desc: "Pick a saved model and effort, or /preset <name>",
    run: (self, args) => (self.cb.onPreset ?? (() => {}))(args, self.modelEl),
  },
  {
    name: "notify",
    desc: "Notifications: /notify on or off",
    run: (self, args) => (self.cb.onNotify ?? (() => {}))(args),
  },
  {
    name: "voice",
    desc: "Say what dictation does in this window",
    run: (self) =>
      self.notice(
        "This window does not record speech. The microphone button and the dictation shortcut focus the field; Settings, Voice tests the dictation engine.",
      ),
  },
  {
    name: "pet",
    desc: "Show the mascot's state",
    run: (self) => self.notice("The mascot's state is in the tray icon and the context ring"),
  },
  {
    name: "help",
    desc: "List the commands",
    run: (self) => self.notice(`Commands: ${SLASH_COMMANDS.map((c) => `/${c.name}`).join(" ")}`),
  },
  {
    name: "quit",
    desc: "Quit Omnix",
    enabled: () => false,
  },
  {
    name: "pr",
    desc: "Draft a pull request prompt",
    enabled: (self) => !!self.diffTotals,
    run: (self) => self.fillCreatePrPrompt(),
  },
  {
    name: "branch",
    desc: "Copy the branch name",
    enabled: (self) => !!self.branch,
    run: (self) => self.copyBranchName(),
  },
];

export class Composer {
  // `onSend(text)`, `onOpenDiffPane()`, `onOpenUsagePopover(anchorEl)`,
  // `onOpenModePicker(anchorEl, currentMode)`,
  // `onDismissDiffBar()` are all optional.
  constructor(el, callbacks = {}) {
    this.el = el;
    this.cb = callbacks;
    this.dictationArmed = false;
    this.permissionMode = "Ask";
    this.rawMode = null;
    // The mode chip's own explicit pick for the next
    // turn, `null` until the user opens the picker and chooses one, which
    // falls back to `rawMode` (the session row's real resolved mode) for
    // both the chip's label and the value `app.js` sends. Kept apart from
    // `rawMode` so a `session.changed` row's own `setPermissionMode` (fired
    // after every turn, not just a session switch) never silently discards
    // a pick still meant for the turn about to be sent.
    this.selectedMode = null;
    // The route event's own provider: the
    // `claude_code` route runs the CLI under the turn's mode (its
    // `--permission-mode`, the bridge asking here for what it would ask),
    // so the chip works there as on an API route; the `codex` route maps
    // the mode onto `codex exec`'s flags and the chip says what each does
    // there (`permissionChip`).
    this.routeProvider = null;
    this.model = { name: "no route yet", effort: null };
    this.diffTotals = null;
    this.branch = null;
    this.projectName = null;
    // The x on the diff bar hides it until the session changes or a fresh
    // set of totals arrives with a different file count; it does not come
    // back just because a `text.delta` triggered another render with the
    // same numbers.
    this.diffBarDismissed = false;
    this.dismissedFileCount = null;
    // `{pct, known}` from status.js's context-usage event, null before the
    // first one arrives for this session.
    this.contextUsage = null;
    this.usageDetail = null;
    // The active row's `rate_limits`, provider id to its latest
    // `rate_limit` item, for the banner above the field and the ring's
    // tooltip; `limitTimer` redraws both once the nearest reset passes.
    this.rateLimits = {};
    this.limitTimer = null;
    // `[{name, mime, data, bytes}]` waiting to go with the next turn, and
    // `[{name, reason}]` files the strip refused, shown until dismissed.
    this.attachments = [];
    this.refusals = [];
    this.pastedCount = 0;
    this.slashOpen = false;
    this.slashSelected = 0;
    this.slashMatches = [];
    // The slots routes, a test's fake in their place.
    this.slotApi = { slots: fetchSlots, setSlot, clearSlot };
    this.build();
  }

  build() {
    this.el.innerHTML = "";

    // Background tasks show only in the right column's own "Background
    // tasks" panel, never as a chip above the composer, so this module
    // does not listen for `omnix:background-tasks`.
    //
    // status.js dispatches this on every `route`/`usage`
    // item it applies, carrying `{pct, known}` for the active session's
    // context ring; see status.js for why the number lives there.
    document.addEventListener("omnix:context-usage", (e) => {
      this.setContextUsage(e.detail ?? null);
    });

    this.diffBarEl = document.createElement("div");
    this.diffBarEl.id = "diff-bar";
    this.diffBarEl.hidden = true;

    const attach = document.createElement("div");
    attach.className = "attachment-strip";
    attach.hidden = true;
    this.attachStripEl = attach;

    const inputBar = document.createElement("div");
    inputBar.id = "input-bar";
    this.input = document.createElement("textarea");
    this.input.id = "turn-input";
    this.input.setAttribute("aria-label", "Message");
    this.input.placeholder = "Type / for commands";

    // The slash menu, a popover anchored
    // above the field. It lives inside `#input-bar` (not `#popovers`, which
    // this module has no reference to; `app.js` builds that element and
    // hands it only to `Popovers`) so its own `position: absolute` needs
    // nothing more than `#input-bar { position: relative }`.
    this.slashMenuEl = document.createElement("div");
    this.slashMenuEl.className = "popover slash-menu";
    this.slashMenuEl.setAttribute("role", "listbox");
    this.slashMenuEl.hidden = true;

    const controls = document.createElement("div");
    controls.id = "composer-controls";

    const plus = iconButton("plus", "Attach files");
    plus.id = "attach-files";
    plus.addEventListener("click", () => this.openPicker());
    // Dev mode's picker: a browser page has no native dialog to call.
    this.fileInput = document.createElement("input");
    this.fileInput.type = "file";
    this.fileInput.multiple = true;
    this.fileInput.hidden = true;
    this.fileInput.addEventListener("change", () => {
      this.addFiles(Array.from(this.fileInput.files ?? []));
      this.fileInput.value = "";
    });

    const mic = document.createElement("button");
    mic.type = "button";
    mic.id = "mic";
    mic.setAttribute("aria-label", "Dictate, press the dictation shortcut");
    mic.title = "Focuses the message field. This window does not record speech yet; test the dictation engine in Settings, Voice.";
    mic.appendChild(svgIcon("mic"));
    const micChevron = svgIcon("chevron-down");
    micChevron.classList.add("mic-chevron");
    mic.appendChild(micChevron);
    mic.addEventListener("click", () => this.input.focus());
    this.micEl = mic;

    // A real popover picker, the model chip's own
    // pattern (`onOpenModelPicker`/`buildModelPicker`) reused for modes,
    // on every route (`permissionChip`).
    this.permissionEl = document.createElement("button");
    this.permissionEl.type = "button";
    this.permissionEl.className = "chip permission-chip";
    this.permissionEl.addEventListener("click", () => {
      if (this.permissionEl.disabled) return;
      (this.cb.onOpenModePicker ?? (() => {}))(this.permissionEl, this.selectedMode ?? this.rawMode ?? "default");
    });

    const spacer = document.createElement("span");
    spacer.className = "spacer";

    // The model chip carries only the provider mark
    // and the real model name (never truncated to a stub), the effort chip
    // is its own control beside it, matching the Claude desktop app's two separate pills.
    this.modelEl = document.createElement("button");
    this.modelEl.type = "button";
    this.modelEl.className = "chip model-chip";
    this.modelEl.appendChild(svgIcon("chevron-down"));
    // The second argument is this route's own `{name, effort, provider,
    // skipped}`: the caller (`app.js`'s `openModelPicker`) has no
    // other way to know the current turn's skipped candidates, since those
    // live only on the `route` event this module already stored off
    // `setModel`, not on `GET /routes`' general candidate table.
    this.modelEl.addEventListener("click", () =>
      (this.cb.onOpenModelPicker ?? (() => {}))(this.modelEl, this.model),
    );

    this.effortEl = document.createElement("button");
    this.effortEl.type = "button";
    this.effortEl.className = "chip effort-chip";
    this.effortEl.hidden = true;
    this.effortEl.addEventListener("click", () =>
      (this.cb.onOpenModelPicker ?? (() => {}))(this.modelEl),
    );

    // The usage popover's own trigger (spec section 8) redrawn as a small
    // ring: filled to the session's
    // real `input tokens / context window` share, hidden whenever that
    // share is unknown (a route with no `context_window`, or no route)
    // rather than drawing an empty or guessed ring.
    this.usageEl = document.createElement("button");
    this.usageEl.type = "button";
    this.usageEl.className = "chip usage-chip";
    this.usageEl.setAttribute("aria-label", "Context used");
    this.usageEl.hidden = true;
    this.usageEl.addEventListener("click", () => (this.cb.onOpenUsagePopover ?? (() => {}))(this.usageEl));
    // The last turn's cache share, `cache 72% hit`, beside
    // the context ring; none when the turn read nothing from the cache.
    this.cacheEl = document.createElement("span");
    this.cacheEl.className = "cache-hit";
    this.cacheEl.hidden = true;

    this.send = document.createElement("button");
    this.send.type = "button";
    this.send.id = "send-turn";
    this.send.className = "send-disc";
    this.send.setAttribute("aria-label", "Send");
    this.renderSendIcon();
    this.send.addEventListener("click", () => this.emitSend());

    // A Stop control during a running turn (there was no
    // caller of `api.abort` anywhere in the client before this). It takes the
    // send disc's own place so there is exactly one filled control at the
    // end of the row, and calls the caller supplied `onAbort` rather than
    // importing `api.js` directly, keeping this module's only dependency on
    // the session id at the call site (`app.js`), which already tracks it.
    this.stop = document.createElement("button");
    this.stop.type = "button";
    this.stop.id = "stop-turn";
    this.stop.className = "send-disc stop-disc";
    this.stop.setAttribute("aria-label", "Stop");
    this.stop.title = "Stop this turn";
    this.stop.hidden = true;
    this.stop.appendChild(svgIcon("stop"));
    this.stop.addEventListener("click", () => (this.cb.onAbort ?? (() => {}))());

    // The field holds only the text and a small
    // send glyph at the right, inside it; the control row (+, mic, mode,
    // and on the right the model, effort and ring) draws BELOW and OUTSIDE
    // the field, not fused inside the same box. `.input-row` is the small
    // inner flex row that keeps the textarea and the send/stop control
    // together while `#composer-controls` becomes a sibling of `inputBar`
    // instead of a child.
    const inputRow = document.createElement("div");
    inputRow.className = "input-row";
    inputRow.append(this.input, this.send, this.stop);

    // Plugin composer actions follow the mode chip.
    const pluginActions = mountPluginSlot("composer", document.createElement("span"));
    controls.append(plus, mic, this.permissionEl, pluginActions, spacer, this.modelEl, this.effortEl, this.cacheEl, this.usageEl);

    // The messages queued while a turn runs (Tab), oldest first,
    // each a removable chip above the field; app.js sends them in order
    // once the turn ends on its own.
    this.queueEl = document.createElement("ul");
    this.queueEl.className = "queued-list";
    this.queueEl.setAttribute("aria-label", "Queued messages");
    this.queueEl.hidden = true;

    // "from <plugin>" above the field while it
    // holds a draft a plugin put there and the user has not touched.
    this.pluginTagEl = document.createElement("div");
    this.pluginTagEl.className = "composer-plugin-tag";
    this.pluginTagEl.hidden = true;

    // A draft starting with `!` is a shell line, said above the
    // field in the plugin tag's quiet register, and while one runs, what
    // runs and that Esc stops it.
    this.shellHintEl = document.createElement("div");
    this.shellHintEl.className = "composer-shell-hint";
    this.shellHintEl.setAttribute("role", "status");
    this.shellHintEl.hidden = true;
    this.shellRunning = null;

    inputBar.append(this.queueEl, attach, this.pluginTagEl, this.shellHintEl, inputRow, this.slashMenuEl, this.fileInput);
    // A quiet line above the composer while a provider's limit
    // is near or hit ("Usage limit reached, resets at 14:30").
    this.limitEl = document.createElement("div");
    this.limitEl.className = "limit-banner";
    this.limitEl.setAttribute("role", "status");
    this.limitEl.hidden = true;

    // The goal bar and the loops strip
    // (`goals.js`), above the field.
    this.trackEl = document.createElement("div");
    this.trackEl.className = "track-bars";
    this.trackEl.hidden = true;

    // A turn waiting out a usage limit, its countdown read
    // off the clock each second, with Wait (folds the banner to its one
    // line), Try now (`POST .../continue`) and Stop.
    this.waitEl = document.createElement("div");
    this.waitEl.className = "wait-banner";
    this.waitEl.setAttribute("role", "status");
    this.waitEl.hidden = true;
    this.waitTextEl = document.createElement("span");
    this.waitTextEl.className = "wait-text";
    this.waitActionsEl = document.createElement("span");
    this.waitActionsEl.className = "wait-actions";
    const waitButton = (label, run) => {
      const b = document.createElement("button");
      b.type = "button";
      b.className = "wait-button";
      b.textContent = label;
      b.addEventListener("click", run);
      return b;
    };
    this.waitActionsEl.append(
      waitButton("Wait", () => {
        this.waitFolded = this.waitUntil;
        this.renderWait();
      }),
      waitButton("Try now", () => (this.cb.onContinue ?? (() => {}))()),
      waitButton("Stop", () => (this.cb.onAbort ?? (() => {}))()),
    );
    this.waitEl.append(this.waitTextEl, this.waitActionsEl);
    this.waitUntil = null;
    this.waitFolded = null;
    this.waitTimer = null;

    this.el.append(this.waitEl, this.limitEl, this.trackEl, this.diffBarEl, inputBar, controls);

    // A pasted image (a screenshot on the clipboard) becomes an attachment;
    // pasted text stays the textarea's own business.
    this.input.addEventListener("paste", (e) => {
      const files = Array.from(e.clipboardData?.files ?? []);
      if (files.length === 0) return;
      e.preventDefault();
      this.addFiles(files);
    });
    // Files dropped anywhere on the field; the outline says where they land.
    inputBar.addEventListener("dragover", (e) => {
      if (!Array.from(e.dataTransfer?.types ?? []).includes("Files")) return;
      e.preventDefault();
      inputBar.classList.add("drop-target");
    });
    inputBar.addEventListener("dragleave", (e) => {
      if (!inputBar.contains(e.relatedTarget)) inputBar.classList.remove("drop-target");
    });
    inputBar.addEventListener("drop", (e) => {
      inputBar.classList.remove("drop-target");
      const files = Array.from(e.dataTransfer?.files ?? []);
      if (files.length === 0) return;
      e.preventDefault();
      this.addFiles(files);
    });

    this.input.addEventListener("input", () => {
      this.clearPluginTag();
      this.updateSlashMenu();
      this.renderShellHint();
    });
    this.input.addEventListener("keydown", (e) => {
      if (this.slashOpen && this.handleSlashKey(e)) return;
      // Esc stops a running `!` line, as in the terminal client.
      if (e.key === "Escape" && this.shellRunning) {
        e.preventDefault();
        (this.cb.onStopShell ?? (() => {}))();
        return;
      }
      if (e.key === "Enter" && !e.shiftKey) {
        e.preventDefault();
        if (this.running) this.emitSteer();
        else this.emitSend();
      } else if (e.key === "Tab" && !e.shiftKey && this.running && this.input.value.trim()) {
        // Only with something typed: an empty field keeps Tab's focus move.
        e.preventDefault();
        this.emitQueue();
      }
    });
    document.addEventListener("mousedown", (e) => {
      if (this.slashOpen && !this.slashMenuEl.contains(e.target) && e.target !== this.input) this.closeSlashMenu();
    });

    this.controlsEl = controls;
    this.renderPermission();
    this.renderModel();
    this.renderEffort();

    // "chips shorten to icon-only before anything truncates
    // to a stub". `data-compact` toggles the CSS rule that hides the model
    // and effort chips' own label text once the row's content no longer
    // fits its own width, checked on resize rather than at a fixed
    // breakpoint so it tracks whatever the sidebar and right column leave
    // the composer, not just the window's own width.
    if (typeof ResizeObserver !== "undefined") {
      const ro = new ResizeObserver(() => this.updateCompact());
      ro.observe(controls);
      this.controlsResizeObserver = ro;
    }
  }

  updateCompact() {
    const el = this.controlsEl;
    if (!el) return;
    // Measured with compact already off, so a row that only just fits is
    // never flipped back and forth every frame.
    el.removeAttribute("data-compact");
    if (el.scrollWidth > el.clientWidth) el.setAttribute("data-compact", "1");
  }

  // ---- Slash menu ---------------------------------------------------

  // Only a "/" at the very start of the field, optionally followed by
  // letters or a hyphen, opens the menu; a "/" anywhere else in a longer
  // message is just a character being typed, not a command.
  // A plugin's commands follow the core's. Text after "/<name> "
  // is a plugin command's arguments, so only that exact plugin name then
  // matches; a core command still takes none. Arguments are one line: a
  // second line closes the menu, so a pasted message is sent as a message.
  updateSlashMenu() {
    const match = /^\/([a-z-]*)(?:[ \t]([^\n]*))?$/i.exec(this.input.value);
    if (!match) {
      this.closeSlashMenu();
      return;
    }
    const query = match[1].toLowerCase();
    this.slashArgs = (match[2] ?? "").trim();
    const taken = new Set([...SLASH_COMMANDS, ...pluginSlashRows()].map((c) => c.name));
    const all = [...SLASH_COMMANDS, ...pluginSlashRows(), ...modSlashRows().filter((c) => !taken.has(c.name))];
    this.slashMatches = all.filter((c) => (match[2] == null ? c.name.startsWith(query) : c.plugin && c.name === query));
    // The command named exactly comes first, so a bare
    // `/mode` and Enter runs `/mode`, never `/model` listed before it.
    const exact = this.slashMatches.findIndex((c) => c.name === query);
    if (exact > 0) this.slashMatches.unshift(...this.slashMatches.splice(exact, 1));
    if (this.slashMatches.length === 0) {
      this.closeSlashMenu();
      return;
    }
    this.slashSelected = 0;
    this.slashOpen = true;
    this.renderSlashMenu();
  }

  renderSlashMenu() {
    this.slashMenuEl.innerHTML = "";
    this.slashMenuEl.hidden = false;
    this.positionSlashMenu();
    this.slashMatches.forEach((cmd, i) => {
      const enabled = cmd.enabled ? cmd.enabled(this) : true;
      const row = document.createElement("button");
      row.type = "button";
      row.className = "menu-row slash-row";
      row.setAttribute("role", "option");
      row.disabled = !enabled;
      if (!enabled) row.title = "Not available right now";
      if (i === this.slashSelected) row.classList.add("selected");
      const name = document.createElement("span");
      name.className = "slash-name";
      // A `/history` row is a past prompt, not a command.
      name.textContent = cmd.history ? cmd.name : `/${cmd.name}`;
      if (cmd.history) row.classList.add("history-row");
      const desc = document.createElement("span");
      desc.className = "slash-desc";
      desc.textContent = cmd.desc;
      row.append(name, desc);
      if (cmd.plugin) Object.assign(row.dataset, { plugin: cmd.plugin, pluginSlot: "slash" });
      row.addEventListener("mousedown", (e) => {
        // `mousedown`, not `click`: the document level `mousedown` listener
        // above would otherwise close the menu (as an outside click) before
        // this handler ever ran.
        e.preventDefault();
        this.slashSelected = i;
        this.runSlashSelected();
      });
      this.slashMenuEl.appendChild(row);
    });
  }

  handleSlashKey(e) {
    if (e.key === "ArrowDown") {
      e.preventDefault();
      this.slashSelected = (this.slashSelected + 1) % this.slashMatches.length;
      this.renderSlashMenu();
      return true;
    }
    if (e.key === "ArrowUp") {
      e.preventDefault();
      this.slashSelected = (this.slashSelected - 1 + this.slashMatches.length) % this.slashMatches.length;
      this.renderSlashMenu();
      return true;
    }
    // Shift+Enter stays a newline, which closes the menu, so a message that
    // starts with a command's name can run on to a second line.
    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      this.runSlashSelected();
      return true;
    }
    if (e.key === "Escape") {
      e.preventDefault();
      this.closeSlashMenu();
      return true;
    }
    return false;
  }

  runSlashSelected() {
    const cmd = this.slashMatches[this.slashSelected];
    this.closeSlashMenu();
    if (!cmd) return;
    this.input.value = "";
    if (cmd.enabled && !cmd.enabled(this)) {
      this.refuseSlash(cmd.name);
      return;
    }
    cmd.run(this, this.slashArgs ?? "");
  }

  // A core command typed in full, with or
  // without trailing text, runs as that command from any send path (Enter,
  // a steer, Tab's queue), never reaching the model as text; one that does
  // not apply now (`/compact` while a turn runs) is refused with a notice.
  takeCoreSlash() {
    const hit = coreSlashCommand(this.input.value, SLASH_COMMANDS.map((c) => c.name));
    if (!hit) return false;
    const cmd = SLASH_COMMANDS.find((c) => c.name === hit.name);
    this.input.value = "";
    this.closeSlashMenu();
    if (cmd.enabled && !cmd.enabled(this)) this.refuseSlash(cmd.name);
    else cmd.run(this, hit.args);
    return true;
  }

  notice(text) {
    (this.cb.onNotice ?? (() => {}))(text);
  }

  // `/history` lists the prompts this client sent, the most
  // frecent first, in the slash menu's own popover; Enter or a click puts
  // the prompt in the field, Escape closes it.
  openHistory() {
    const entries = frecent(loadHistory()).slice(0, 20);
    if (entries.length === 0) {
      this.notice("No prompt history yet");
      return;
    }
    this.slashMatches = entries.map((entry) => {
      const { label, note } = historyRow(entry);
      return {
        history: true,
        name: label,
        desc: note,
        run: (self) => {
          self.input.value = entry.text;
          self.input.focus();
        },
      };
    });
    this.slashArgs = "";
    this.slashSelected = 0;
    this.slashOpen = true;
    this.renderSlashMenu();
  }

  // `/slot` and its forms, each one call to the slots
  // routes; `/slot` lists the ten in the slash menu's popover, as
  // `/history` does, and a pick or `/slot <n>` puts the text in the field,
  // never sent. Returns once the call is answered.
  async runSlot(args) {
    const ask = parseSlot(args);
    if (ask.error) {
      this.notice(ask.error);
      return;
    }
    let body;
    try {
      if (ask.verb === "set") body = await this.slotApi.setSlot(ask.n, ask.text);
      else if (ask.verb === "clear") body = await this.slotApi.clearSlot(ask.n);
      else body = await this.slotApi.slots();
    } catch (err) {
      this.notice(`slot: ${err?.reason ?? err?.message ?? err}`);
      return;
    }
    const list = body?.slots ?? [];
    if (ask.verb === "set") this.notice(`Slot ${ask.n} saved`);
    else if (ask.verb === "clear") this.notice(`Slot ${ask.n} cleared`);
    else if (ask.verb === "get") this.slotIntoField(list, ask.n);
    else this.openSlots(list);
  }

  slotIntoField(list, n) {
    const text = list.find((s) => s.n === n)?.text ?? "";
    if (!text) {
      this.notice(`Slot ${n} is empty; /slot ${n} set <text> stores one`);
      return;
    }
    this.input.value = text;
    this.input.focus();
    this.notice(`Slot ${n} is in the composer`);
  }

  openSlots(list) {
    this.slashMatches = Array.from({ length: 10 }, (_, i) => {
      const slot = list.find((s) => s.n === i + 1) ?? { n: i + 1, text: "" };
      return {
        history: true,
        name: slotLabel(slot),
        desc: slot.name ?? "",
        run: (self) => self.slotIntoField(list, slot.n),
      };
    });
    this.slashArgs = "";
    this.slashSelected = 0;
    this.slashOpen = true;
    this.renderSlashMenu();
  }

  refuseSlash(name) {
    if (name === "quit") {
      this.notice("Close the window to quit");
      return;
    }
    const when = this.running ? "while a turn runs" : "now";
    (this.cb.onNotice ?? (() => {}))(`/${name} is not available ${when}`);
  }

  closeSlashMenu() {
    this.slashOpen = false;
    this.slashMenuEl.hidden = true;
    this.slashMenuEl.innerHTML = "";
  }

  // `#input-bar` clips its own children to its rounded corners (`overflow:
  // hidden`, composer.css), so the menu is drawn `position: fixed` from the
  // field's own rect, above it, the same technique popovers.js's
  // `positionNear` uses for the account and usage popovers.
  positionSlashMenu() {
    const rect = this.input.getBoundingClientRect();
    this.slashMenuEl.style.position = "fixed";
    this.slashMenuEl.style.left = `${rect.left}px`;
    this.slashMenuEl.style.width = `${Math.min(320, rect.width)}px`;
    this.slashMenuEl.style.bottom = `${window.innerHeight - rect.top + 4}px`;
  }

  // ---- Sending, attachments ------

  // A line starting with `!` runs the rest in the session's
  // terminal (`shell.js` through `onShell`), from any send path, never as a
  // turn, a steer or a queued message; a failure says why, and puts the
  // line back only when the command never ran.
  async takeShell() {
    const text = this.input.value.trim();
    if (!text.startsWith("!")) return false;
    const command = text.slice(1).trim();
    if (!command) {
      this.notice("! runs a command in this session's terminal: !ls");
      return true;
    }
    this.input.value = "";
    this.renderShellHint();
    rememberPrompt(text);
    try {
      await (this.cb.onShell ?? (() => {}))(command);
    } catch (err) {
      if (!err?.ran && !this.input.value) this.input.value = text;
      this.notice(err?.reason ?? err?.message ?? String(err));
    }
    this.renderShellHint();
    return true;
  }

  // The running line from `app.js` (`{command}` or null).
  setShellRunning(running) {
    this.shellRunning = running ?? null;
    this.renderShellHint();
  }

  renderShellHint() {
    if (!this.shellHintEl) return;
    if (this.shellRunning) {
      this.shellHintEl.textContent = `Running ! ${this.shellRunning.command}… (Esc stops it)`;
      this.shellHintEl.hidden = false;
    } else if (this.input.value.trimStart().startsWith("!")) {
      this.shellHintEl.textContent = "Shell mode: Enter runs this in the session's terminal";
      this.shellHintEl.hidden = false;
    } else {
      this.shellHintEl.hidden = true;
    }
  }

  async emitSend() {
    this.clearPluginTag();
    if (this.takeCoreSlash()) return;
    if (await this.takeShell()) return;
    await this.reading;
    const text = this.input.value.trim();
    if (!text && this.attachments.length === 0) return;
    const attachments = this.attachments.map(({ name, mime, data }) => ({ name, mime, data }));
    this.input.value = "";
    const sent = await (this.cb.onSend ?? (() => true))(text, attachments);
    if (sent !== false) rememberPrompt(text);
    if (sent === false) {
      // The strip stays as it was, so a refused file can be removed and
      // the rest sent again; the text comes back unless something new was
      // typed meanwhile.
      if (!this.input.value) this.input.value = text;
      return;
    }
    this.attachments = [];
    this.refusals = [];
    this.renderStrip();
  }

  // Enter while a turn runs steers it with the typed text. Files
  // cannot ride on a steer, so a message carrying some is queued instead.
  async emitSteer() {
    this.clearPluginTag();
    if (this.takeCoreSlash()) return;
    if (await this.takeShell()) return;
    await this.reading;
    if (this.attachments.length > 0) return this.emitQueue();
    const text = this.input.value.trim();
    if (!text) return;
    this.input.value = "";
    rememberPrompt(text);
    (this.cb.onSteer ?? (() => {}))(text);
  }

  // Tab while a turn runs: the message, files and all, waits in the queue.
  async emitQueue() {
    this.clearPluginTag();
    if (this.takeCoreSlash()) return;
    if (await this.takeShell()) return;
    await this.reading;
    const text = this.input.value.trim();
    if (!text && this.attachments.length === 0) return;
    const attachments = this.attachments;
    this.input.value = "";
    this.attachments = [];
    this.refusals = [];
    this.renderStrip();
    rememberPrompt(text);
    (this.cb.onQueue ?? (() => {}))({ text, attachments });
  }

  // The queued messages as chips, the text and then how many files ride
  // along; `onRemove(i)` drops the i-th.
  setQueue(items, onRemove) {
    this.queueEl.replaceChildren(
      ...items.map((item, i) => {
        const li = document.createElement("li");
        li.className = "queued-chip";
        const text = document.createElement("span");
        text.className = "queued-text";
        text.textContent = item.text;
        text.title = item.text;
        li.appendChild(text);
        if (item.attachments.length > 0) {
          const files = document.createElement("span");
          files.className = "queued-files";
          files.textContent = item.attachments.length === 1 ? "1 file" : `${item.attachments.length} files`;
          li.appendChild(files);
        }
        const remove = document.createElement("button");
        remove.type = "button";
        remove.className = "queued-remove";
        remove.setAttribute("aria-label", "Remove queued message");
        remove.title = "Remove queued message";
        remove.appendChild(svgIcon("close"));
        remove.addEventListener("click", () => onRemove(i));
        li.appendChild(remove);
        return li;
      }),
    );
    this.queueEl.hidden = items.length === 0;
  }

  // The plus button: the app's own multi select dialog (`pick_files`), or
  // the hidden file input in dev mode.
  async openPicker() {
    if (!isTauriApp) {
      this.fileInput.click();
      return;
    }
    try {
      for (const picked of (await pickFiles()) ?? []) this.addPicked(picked);
    } catch (err) {
      this.showRefusal("", String(err));
    }
  }

  // `pick_files`' own rows: `{name, mime, bytes, data}`, `data` null for a
  // file the command did not read because it is over the limit.
  addPicked({ name, mime, bytes, data }) {
    const reason = attachmentRefusal(name, mime ?? "", bytes ?? 0, this.attachments.length) ?? (data ? null : "could not be read");
    if (reason) this.refusals.push({ name, reason });
    else this.attachments.push({ name, mime: mime ?? "", data, bytes });
    this.renderStrip();
  }

  // Reading is async; a send pressed meanwhile waits for it (`emitSend`),
  // so a file dropped a moment before Enter still goes with the turn.
  // The draft's own lists are taken now: a read still going when the user
  // leaves the session lands in that session's draft, never the next one's.
  addFiles(files) {
    const draft = { attachments: this.attachments, refusals: this.refusals };
    return this.queueReading(() => this.readFiles(files, draft));
  }

  // Runs `read` after any reading already queued, as the one a send waits
  // for; a fork's refilled files (app.js) queue here too.
  queueReading(read) {
    const previous = this.reading ?? Promise.resolve();
    this.reading = previous.then(read);
    return this.reading;
  }

  async readFiles(files, { attachments, refusals }) {
    for (const file of files) {
      let name = file.name || "";
      if (!name || name === "image.png") {
        this.pastedCount += 1;
        name = `pasted-${this.pastedCount}.${extensionOf(name) || file.type.split("/")[1] || "png"}`;
      }
      const mime = attachmentMime(name, file.type);
      const reason = attachmentRefusal(name, mime, file.size, attachments.length);
      if (reason) {
        refusals.push({ name, reason });
        continue;
      }
      const data = await readBase64(file);
      attachments.push({ name, mime, data, bytes: file.size });
    }
    this.renderStrip();
  }

  // A refusal from the server itself (its 400), shown in the strip.
  showRefusal(name, reason) {
    this.refusals.push({ name, reason });
    this.renderStrip();
  }

  renderStrip() {
    const strip = this.attachStripEl;
    strip.innerHTML = "";
    strip.hidden = this.attachments.length === 0 && this.refusals.length === 0;
    this.attachments.forEach((a, i) => {
      const tile = document.createElement("div");
      tile.className = "attach-tile";
      tile.title = a.name;
      if (a.mime.startsWith("image/")) {
        const img = document.createElement("img");
        img.src = `data:${a.mime};base64,${a.data}`;
        img.alt = a.name;
        // Bytes the browser cannot draw read as a file tile, not a broken
        // image; the server says why when it refuses them.
        img.addEventListener("error", () => {
          tile.classList.add("is-file");
          img.replaceWith(svgIcon("file"), nameLabel(a.name));
        });
        tile.appendChild(img);
      } else {
        tile.classList.add("is-file");
        tile.append(svgIcon("file"), nameLabel(a.name));
      }
      const size = document.createElement("span");
      size.className = "attach-size";
      size.textContent = sizeLabel(a.bytes);
      tile.appendChild(size);
      tile.appendChild(
        removeButton(`Remove ${a.name}`, () => {
          this.attachments.splice(i, 1);
          this.renderStrip();
        }),
      );
      strip.appendChild(tile);
    });
    this.refusals.forEach((r, i) => {
      const note = document.createElement("div");
      note.className = "attach-refusal";
      note.setAttribute("role", "alert");
      const text = document.createElement("span");
      text.textContent = r.name ? `${r.name}: ${r.reason}` : r.reason;
      note.appendChild(text);
      note.appendChild(
        removeButton("Dismiss", () => {
          this.refusals.splice(i, 1);
          this.renderStrip();
        }),
      );
      strip.appendChild(note);
    });
  }

  focus() {
    this.input.focus();
  }

  // A draft (text, files, refusals) belongs to one session. The
  // app takes it off the composer when the user leaves a session and puts
  // that session's own back on return, so no draft follows into another.
  takeDraft() {
    const draft = { text: this.input.value, attachments: this.attachments, refusals: this.refusals };
    this.putDraft(null);
    return draft;
  }

  putDraft(draft) {
    this.clearPluginTag();
    this.input.value = draft?.text ?? "";
    this.attachments = draft?.attachments ?? [];
    this.refusals = draft?.refusals ?? [];
    // A read still going belongs to the draft it was queued on, so a send
    // here never waits on it.
    this.reading = null;
    this.closeSlashMenu();
    this.renderStrip();
    this.input.scrollTop = 0;
  }

  // ---- The bar above the composer --

  // `totals` is `{files, added, removed}` or null; `branch` the session's
  // real git branch (null when the cwd is not a git repo, or in dev mode
  // where there is no filesystem to read one from, `api.js`'s `gitInfo`);
  // `projectName` is the folder name of that cwd, when the caller has one.
  // Every field here already comes from real data the app already collects
  // (the session's own diff, `api.js`'s Tauri-only `git_info` command): no
  // new route was needed for this bar.
  setDiffBar(totals, branch, projectName) {
    const sameShape = this.branch === branch && this.dismissedFileCount === (totals?.files ?? null);
    this.diffTotals = totals;
    this.branch = branch;
    this.projectName = projectName ?? this.projectName;
    if (!totals || totals.files === 0 || !branch) {
      this.diffBarEl.hidden = true;
      this.diffBarEl.innerHTML = "";
      this.diffBarDismissed = false;
      this.dismissedFileCount = null;
      return;
    }
    if (this.diffBarDismissed && sameShape) {
      // The same diff the user already dismissed with the x; a re-render
      // from an unrelated event (a `text.delta`) must not resurrect it.
      return;
    }
    this.diffBarDismissed = false;
    this.diffBarEl.innerHTML = "";

    const left = document.createElement("div");
    left.className = "diff-bar-left";
    if (this.projectName) {
      const project = document.createElement("span");
      project.className = "diff-bar-project";
      project.textContent = this.projectName;
      left.appendChild(project);
    }
    const branchEl = document.createElement("span");
    branchEl.className = "diff-bar-branch";
    branchEl.textContent = branch;
    left.appendChild(branchEl);

    const right = document.createElement("div");
    right.className = "diff-bar-right";

    const totalsBtn = document.createElement("button");
    totalsBtn.type = "button";
    totalsBtn.className = "diff-bar-totals";
    totalsBtn.title = "Review the changed files";
    const added = document.createElement("span");
    added.className = "count-added";
    added.textContent = `+${totals.added}`;
    const removed = document.createElement("span");
    removed.className = "count-removed";
    removed.textContent = `-${totals.removed}`;
    totalsBtn.append(added, document.createTextNode(" "), removed);
    totalsBtn.addEventListener("click", () => (this.cb.onOpenDiffPane ?? (() => {}))());

    right.append(totalsBtn, this.buildCreatePrButton(), this.buildDiffBarClose());
    this.diffBarEl.append(left, right);
    this.diffBarEl.hidden = false;
  }

  // The split button: the main half fills the composer with
  // a prompt asking the agent to open the PR; it never pushes or calls
  // GitHub itself, since only the user sends what the agent drafts.
  // The caret opens a two-row dropdown: the same action, and "Copy branch
  // name". Built fresh on every `setDiffBar` call rather than kept across
  // renders, the same way `buildAccountMenu` in popovers.js is: cheap DOM,
  // no state worth keeping between opens.
  buildCreatePrButton() {
    const wrap = document.createElement("div");
    wrap.className = "create-pr-split";

    const main = document.createElement("button");
    main.type = "button";
    main.className = "create-pr-main";
    main.textContent = "Create PR";
    main.addEventListener("click", () => this.fillCreatePrPrompt());

    const caret = document.createElement("button");
    caret.type = "button";
    caret.className = "create-pr-caret";
    caret.setAttribute("aria-label", "More PR actions");
    caret.appendChild(svgIcon("chevron-down"));

    const menu = document.createElement("div");
    menu.className = "popover create-pr-menu";
    menu.hidden = true;
    menu.appendChild(
      menuRow("pr", "Create PR", null, () => {
        this.fillCreatePrPrompt();
        menu.hidden = true;
      }),
    );
    menu.appendChild(
      menuRow("branch", "Copy branch name", null, () => {
        this.copyBranchName();
        menu.hidden = true;
      }),
    );

    caret.addEventListener("click", (e) => {
      e.stopPropagation();
      menu.hidden = !menu.hidden;
    });
    const onOutside = (e) => {
      if (!wrap.contains(e.target)) menu.hidden = true;
    };
    document.addEventListener("mousedown", onOutside);

    wrap.append(main, caret, menu);
    return wrap;
  }

  buildDiffBarClose() {
    const close = document.createElement("button");
    close.type = "button";
    close.className = "diff-bar-close";
    close.setAttribute("aria-label", "Hide this bar");
    close.title = "Hide this bar";
    close.textContent = "×";
    close.addEventListener("click", () => {
      this.diffBarEl.hidden = true;
      this.diffBarDismissed = true;
      this.dismissedFileCount = this.diffTotals?.files ?? null;
    });
    return close;
  }

  // A plugin's `api.composer.set(text)`. The field
  // takes the text as a draft the user still has to send, never sent from
  // here, tagged with the plugin's name until the user edits it, sends it
  // or switches session. The user's own text is never replaced: only an
  // empty field, or an earlier plugin draft no one touched.
  pluginDraft(text, from) {
    if (this.input.value !== "" && this.pluginTagEl.hidden) throw new Error("the composer holds the user's own text");
    this.input.value = text;
    this.pluginTagEl.textContent = `from ${from}`;
    this.pluginTagEl.hidden = text === "";
    this.closeSlashMenu();
  }

  clearPluginTag() {
    this.pluginTagEl.hidden = true;
    this.pluginTagEl.textContent = "";
  }

  // Fills the field, never sends: the user reviews and sends it
  // themselves, so no push starts from the page.
  fillCreatePrPrompt() {
    const branch = this.branch ? ` on ${this.branch}` : "";
    const totals = this.diffTotals ? ` (+${this.diffTotals.added} -${this.diffTotals.removed})` : "";
    this.input.value = `Open a pull request for the changes${branch}${totals}.`;
    this.input.focus();
    this.input.setSelectionRange(this.input.value.length, this.input.value.length);
  }

  copyBranchName() {
    if (!this.branch) return;
    navigator.clipboard?.writeText(this.branch).catch(() => {});
  }

  // `mode` is the session row's real resolved permission mode
  // (`default`, `plan`, `acceptEdits`, `dontAsk`, `bypassPermissions`,
  // docs/omnix.md 4.10's `GET /sessions` row). Fired
  // on every `session.changed` row, not just a session switch, so it never
  // touches `selectedMode`, that would silently
  // discard a pick still meant for the turn about to be sent. `resetMode`
  // below is the one that also clears it, for an actual session switch.
  setPermissionMode(mode) {
    this.rawMode = mode;
    this.renderPermission();
  }

  // A session switch (`app.js`'s `selectSession`),
  // where a mode picked for the session just left behind has no business
  // surviving onto this one; seeds both fields from the newly active
  // session's own row.
  resetMode(mode) {
    this.rawMode = mode;
    this.selectedMode = null;
    this.renderPermission();
  }

  // The mode picker's own commit: `app.js`'s
  // `openModePicker` calls this once a row is picked, the same shape
  // `setModel` already is for the model chip.
  setMode(mode) {
    this.selectedMode = mode;
    this.renderPermission();
  }

  renderPermission() {
    const chip = permissionChip(this.routeProvider, this.selectedMode ?? this.rawMode);
    this.permissionMode = chip.label;
    this.permissionEl.innerHTML = "";
    this.permissionEl.disabled = chip.disabled;
    const label = document.createElement("span");
    label.className = "label-text";
    label.textContent = chip.label;
    this.permissionEl.append(label, svgIcon("chevron-down"));
    this.permissionEl.title = chip.title;
  }

  // `skipped` (the model chip popover also shows
  // the route and the skipped candidates) is the route event's own
  // `data.skipped` list, `[{provider, model, reason}]`, the candidates the
  // router passed over this turn, docs/omnix.md 4.10's `route` item. Optional so
  // a caller with none to report (a picker pick) passes nothing.
  setModel(name, effort, provider, skipped) {
    this.model = { name: name ?? "no route yet", effort: effort ?? null, provider: provider ?? null, skipped: skipped ?? [] };
    this.routeProvider = provider ?? this.routeProvider;
    this.renderModel();
    this.renderEffort();
    this.renderPermission();
  }

  renderModel() {
    this.modelEl.innerHTML = "";
    const mark = markElement(this.model.provider, this.model.name, 14);
    if (mark) this.modelEl.appendChild(mark);
    const label = document.createElement("span");
    label.className = "label-text";
    label.textContent = this.model.name === "no route yet" ? this.model.name : modelDisplayName(this.model.name);
    this.modelEl.title = this.model.name === "no route yet" ? "" : this.model.name;
    this.modelEl.append(label, svgIcon("chevron-down"));
    this.updateCompact();
  }

  // The effort chip is its own control (hidden rather than shown empty
  // when the current route carries no effort: a `local` candidate, or no route).
  renderEffort() {
    this.effortEl.hidden = !this.model.effort;
    if (this.model.effort) this.effortEl.textContent = effortLabel(this.model.effort);
    this.updateCompact();
  }

  // `{pct, known}` from status.js. `pct` is
  // rounded 0 to 100; `known` false hides the ring entirely rather than
  // drawing one at 0%, since a 0% ring and an unknown one look identical
  // and mean different things. `cost` and `state` come on the same
  // event from status.js, and this tooltip is the one place they show.
  //
  // The tooltip also carries each provider's latest rate limit
  // (`setRateLimits`), one line each.
  setContextUsage(detail) {
    this.usageDetail = detail ?? null;
    this.contextUsage = detail && detail.known ? { pct: Math.max(0, Math.min(100, detail.pct)) } : null;
    this.usageEl.hidden = !this.contextUsage;
    if (!this.contextUsage) return;
    this.usageEl.innerHTML = "";
    this.usageEl.appendChild(ringIcon(this.contextUsage.pct));
    const bits = [`${this.contextUsage.pct}% of context used`];
    if (detail?.cost) bits.push(detail.cost);
    if (detail?.state) bits.push(detail.state);
    const limits = Object.values(this.rateLimits).map(limitLine).filter(Boolean);
    this.usageEl.title = [bits.join(" · "), ...limits].join("\n");
  }

  // The active session row's `rate_limits` (`{}` or missing
  // before any). The banner shows the worst limit that is near
  // (`warning`) or hit (`rejected`) and whose reset is still ahead; one
  // whose reset passed reads as lifted, since the provider said when it
  // would be.
  setRateLimits(rateLimits) {
    const next = rateLimits && typeof rateLimits === "object" ? rateLimits : {};
    if (JSON.stringify(next) === JSON.stringify(this.rateLimits)) return;
    this.rateLimits = next;
    this.renderLimits();
  }

  renderLimits() {
    clearTimeout(this.limitTimer);
    this.limitTimer = null;
    const now = Date.now() / 1000;
    const live = Object.values(this.rateLimits).filter(
      (l) => l && (l.status === "warning" || l.status === "rejected") && !(typeof l.resets_at === "number" && l.resets_at <= now),
    );
    // A hit limit first, then the warning closest to its limit, then the
    // one resetting soonest.
    const hit = (l) => (l.status === "rejected" ? 0 : 1);
    const worst =
      [...live].sort(
        (a, b) =>
          hit(a) - hit(b) ||
          (b.utilization ?? -1) - (a.utilization ?? -1) ||
          (a.resets_at ?? Number.MAX_VALUE) - (b.resets_at ?? Number.MAX_VALUE),
      )[0] ?? null;
    this.limitEl.hidden = !worst;
    this.limitEl.textContent = worst ? bannerText(worst) : "";
    this.limitEl.classList.toggle("limit-hit", worst?.status === "rejected");
    const next = live.map((l) => l.resets_at).filter((t) => typeof t === "number").sort((a, b) => a - b)[0];
    if (next) this.limitTimer = setTimeout(() => this.renderLimits(), Math.min((next - now) * 1000 + 500, 2 ** 31 - 1));
    this.setContextUsage(this.usageDetail);
  }

  // The active row's `waiting_until` (unix seconds), null
  // once the turn stopped waiting.
  setWaiting(until) {
    const next = typeof until === "number" ? until : null;
    if (next === this.waitUntil) return;
    this.waitUntil = next;
    this.renderWait();
  }

  renderWait() {
    clearInterval(this.waitTimer);
    this.waitTimer = null;
    this.waitEl.hidden = this.waitUntil == null;
    if (this.waitUntil == null) return;
    const draw = () => {
      this.waitTextEl.textContent = waitText(this.waitUntil);
    };
    draw();
    this.waitActionsEl.hidden = this.waitFolded === this.waitUntil;
    this.waitTimer = setInterval(draw, 1000);
  }

  // The last turn's cache share, null for none.
  setCacheHit(pct) {
    const known = typeof pct === "number";
    this.cacheEl.hidden = !known;
    this.cacheEl.textContent = known ? `cache ${pct}% hit` : "";
  }

  setDictationArmed(armed) {
    this.dictationArmed = armed;
    this.renderSendIcon();
  }

  // Gap item, Stop control: `running` is the active session's own row
  // (`GET /sessions`'s `running` field, docs/omnix.md 4.10), set by `app.js` on
  // every `onSessionChanged` and on session select so the control tracks the
  // real server state rather than a locally guessed "a turn was just sent".
  //
  // While it runs the field stays live, Enter steers the turn and
  // Tab queues the message; the placeholder says so.
  //
  // `awaiting` (the row waits on an approval) shows Stop too, which
  // cancels the waiting call; nothing runs to steer, so Enter still sends.
  setRunning(running, awaiting = false) {
    this.running = !!running;
    this.send.hidden = !!(running || awaiting);
    this.stop.hidden = !(running || awaiting);
    this.input.placeholder = running ? "Enter to steer, Tab to queue" : "Type / for commands";
  }

  renderSendIcon() {
    this.send.innerHTML = "";
    this.send.appendChild(svgIcon(this.dictationArmed ? "waveform" : "arrow-up"));
  }
}

// The one place a raw model id ("claude-opus-5-5") is turned into a
// display name. Generic, not a lookup table, since new
// ids arrive from the server (`GET /routes`) faster than this file could
// keep a table current, and "any unknown id is shown tidied, never cut
// short" rules a table with a silent fallback to the raw id out anyway.
//
// Tokens split on "-"/"_"; a leading "claude" is dropped (the provider mark
// beside the chip already says who makes it); consecutive pure-digit tokens
// merge into one dotted version number ("5","5" -> "5.5"); a short
// all-letter token (3 characters or fewer, "gpt", "oss") reads as an
// acronym and is upper-cased whole, everything else title-cased. A digit
// group is joined to an immediately preceding acronym with a hyphen
// ("GPT-5"), and with a space everywhere else ("Opus 5.5", "Sonnet 5"),
// which is also what keeps "Opus" and its version number from reading as
// one hyphenated word the way the acronym case does.
export function modelDisplayName(id) {
  if (!id) return "";
  let tokens = id.split(/[-_]/).filter(Boolean);
  if (tokens[0]?.toLowerCase() === "claude") tokens = tokens.slice(1);
  if (tokens.length === 0) return id;

  const merged = [];
  for (const tok of tokens) {
    const prev = merged[merged.length - 1];
    if (/^\d+$/.test(tok) && prev !== undefined && /^\d+(\.\d+)*$/.test(prev)) {
      merged[merged.length - 1] = `${prev}.${tok}`;
    } else {
      merged.push(tok);
    }
  }

  const infos = merged.map((tok) => {
    if (/^\d+(\.\d+)*$/.test(tok)) return { text: tok, acronym: false, digit: true };
    if (/^[a-z]+$/i.test(tok) && tok.length <= 3) return { text: tok.toUpperCase(), acronym: true, digit: false };
    if (/^[a-z]+$/i.test(tok)) return { text: tok.charAt(0).toUpperCase() + tok.slice(1).toLowerCase(), acronym: false, digit: false };
    return { text: tok.replace(/[a-z]+$/i, (m) => m.toUpperCase()), acronym: false, digit: false };
  });

  let out = infos[0]?.text ?? "";
  for (let i = 1; i < infos.length; i++) {
    out += (infos[i - 1].acronym && infos[i].digit ? "-" : " ") + infos[i].text;
  }
  return out || id;
}

// The effort pill's own label ("Low, Medium, High, Max or xhigh as
// labelled by the provider"): every value capitalises except `xhigh`, which
// the Claude Code and Codex desktop apps and `claude --help` spell lower
// case as one word.
export function effortLabel(effort) {
  if (!effort) return "";
  if (effort === "xhigh") return "xhigh";
  return effort.charAt(0).toUpperCase() + effort.slice(1);
}

// The modes the chip and Settings > General offer, in Claude Code's order
// and words (docs/omnix.md 4.10): `value` is
// what a turn sends, `chip` the chip's short label, `desc` the row's line
// and title. `dontAsk` is a mode a settings file may set but neither
// picker offers; the chip still names it (`permissionModeLabel`).
export const MODES = [
  { value: "default", label: "Ask", chip: "Ask", desc: "Asks before edits and commands, reads never ask" },
  { value: "auto", label: "Auto", chip: "Auto", desc: "Claude Code's classifier decides, risky calls still ask" },
  { value: "acceptEdits", label: "Accept edits", chip: "Edits", desc: "File edits run unasked, commands still ask" },
  { value: "plan", label: "Plan", chip: "Plan", desc: "Reads and plans, changes nothing" },
  { value: "bypassPermissions", label: "Bypass permissions", chip: "Bypass", desc: "nothing asks, nothing is checked" },
];

// The mode chip's picker: the model chip's own popover
// pattern (`buildModelPicker` below), stripped to a plain list since a mode
// carries no candidates or efforts of its own. `current` is the mode string
// the chip is showing now (`composer.js`'s `selectedMode ?? rawMode`, or
// `"default"` before either exists); `onPick(mode)` fires once, right
// before the caller (`app.js`'s `openModePicker`) closes the popover, the
// same contract `buildModelPicker`'s own `onPick` keeps.
export function buildModePicker(current, onPick, provider = null) {
  const wrap = document.createElement("div");
  wrap.className = "popover mode-picker";
  wrap.setAttribute("role", "menu");

  for (const mode of MODES) {
    const row = document.createElement("button");
    row.type = "button";
    row.className = "menu-row mode-picker-row";
    row.setAttribute("role", "menuitemradio");
    const isCurrent = mode.value === current;
    row.setAttribute("aria-checked", String(isCurrent));
    if (isCurrent) row.classList.add("selected");
    row.tabIndex = 0;
    row.dataset.mode = mode.value;
    // On the codex route each row says what the mode does there (the
    // chip's own words), never Claude Code's classifier.
    const words = provider === "codex" ? CODEX_WORDS[mode.value] : mode.desc;
    row.title = words;
    const label = document.createElement("span");
    label.className = "mode-picker-label";
    label.textContent = mode.label;
    const desc = document.createElement("span");
    desc.className = "mode-picker-desc";
    desc.textContent = words;
    row.append(label, desc);
    row.addEventListener("click", () => onPick(mode.value));
    wrap.appendChild(row);
  }

  // Keyboard: arrows move, Enter picks, the same handling
  // `buildModelPicker`'s own candidate list uses.
  wrap.addEventListener("keydown", (e) => {
    const items = Array.from(wrap.querySelectorAll('[role="menuitemradio"]'));
    const focusIndex = items.indexOf(document.activeElement);
    if (e.key === "ArrowDown" || e.key === "ArrowRight") {
      e.preventDefault();
      (items[(focusIndex + 1 + items.length) % items.length] ?? items[0]).focus();
    } else if (e.key === "ArrowUp" || e.key === "ArrowLeft") {
      e.preventDefault();
      (items[(focusIndex - 1 + items.length) % items.length] ?? items[0]).focus();
    } else if (e.key === "Enter" && focusIndex >= 0) {
      e.preventDefault();
      items[focusIndex].click();
    }
  });

  queueMicrotask(() => wrap.querySelector(".mode-picker-row.selected")?.focus());
  return wrap;
}

// The picker's sections, the route's own candidates first
// (each with its catalog entry's alias, window and price when the catalog
// knows it), then every other model `GET /routes`' `models` lists for the
// route's providers, one section per provider in the order they arrive.
// Pure, so dev/diff_test.mjs asserts it without a DOM.
const PROVIDER_LABELS = {
  claude_code: "Claude Code",
  anthropic: "Anthropic API",
  openai: "OpenAI API",
  deepseek: "DeepSeek",
  local: "Local",
  codex: "Codex",
};

export function pickerSections(candidates, models = []) {
  const same = (a, b) => a.provider === b.provider && a.model === b.model;
  const route = candidates.map((c) => {
    const known = models.find((m) => same(m, c));
    return { ...known, ...c, efforts: c.efforts ?? known?.efforts ?? [] };
  });
  const sections = [{ label: "This route", rows: route }];
  for (const m of models) {
    if (route.some((c) => same(c, m))) continue;
    let section = sections.find((s) => s.provider === m.provider);
    if (!section) {
      section = { label: PROVIDER_LABELS[m.provider] ?? m.provider, provider: m.provider, rows: [] };
      sections.push(section);
    }
    section.rows.push({ ...m, efforts: m.efforts ?? [] });
  }
  return sections;
}

// A row is the current pick by provider and model, since
// the same id can sit under two headings (the plan and the API key); a
// choice remembered with no provider matches the first row of the model.
export function isCurrentPick(row, current) {
  return row.model === current?.model && (!current?.provider || row.provider === current.provider);
}

// `ultrathink` (Claude Code 2.1.311's keyword) raises a turn to
// `xhigh`, or the candidate's highest effort below it, never lowering the
// effort it would run at anyway: the terminal's `tui/ultrathink.rs` rule,
// both run against `apps/omnix/src/tui/ultrathink_cases.json`. The word
// counts standalone in any ASCII case, never inside code, quotes,
// brackets, a path or a URL. Code is the same simplified reading of
// CommonMark: a fence of three or more backticks or tildes opening a line,
// the text's last line included (its info string is code too), with no
// backtick in a backtick fence's info string, closed by a line opening
// with a run at least as long followed by nothing but spaces or tabs, else
// running to the end; a fence may interrupt a paragraph. Elsewhere an
// exact length backtick span, across lines too. Not modelled: a blank line
// ending a span, tab or four space indented fences.
const ULTRATHINK = "ultrathink";
const ENCLOSURES = [['"', '"'], ["'", "'"], ["“", "”"], ["‘", "’"], ["(", ")"], ["[", "]"], ["{", "}"], ["<", ">"]];
const EFFORT_RANKS = ["low", "medium", "high", "xhigh", "max", "ultra"];

// Rust's `char::is_alphanumeric`: Alphabetic or Numeric.
function letterOrDigit(c) {
  return c !== undefined && /[\p{Alphabetic}\p{N}]/u.test(c);
}

// Rust's `to_ascii_lowercase`, one character at a time.
function asciiLower(c) {
  return c >= "A" && c <= "Z" ? c.toLowerCase() : c;
}

function runOf(chars, i) {
  let run = 0;
  while (chars[i + run] === chars[i]) run += 1;
  return run;
}

// Rust's `char::is_whitespace`, the Unicode White_Space set.
function isWhitespace(c) {
  return c !== undefined && /[\t\n\v\f\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]/u.test(c);
}

// Whether `i` opens a line, after at most three spaces.
function opensLine(chars, i) {
  let spaces = 0;
  while (spaces < i && chars[i - spaces - 1] === " ") spaces += 1;
  return spaces <= 3 && (spaces === i || chars[i - spaces - 1] === "\n");
}

// Just past a fenced code block opening at `i`: past the first later line
// opening with a run of the same character at least as long followed by
// nothing but spaces or tabs, or the text's end, which also ends the
// opening line; null when `i` opens no fence.
function blockFenceEnd(chars, i) {
  const c = chars[i];
  const run = runOf(chars, i);
  if ((c !== "`" && c !== "~") || run < 3 || !opensLine(chars, i)) return null;
  const nl = chars.indexOf("\n", i);
  const eol = nl < 0 ? chars.length : nl;
  if (c === "`" && chars.slice(i + run, eol).includes("`")) return null;
  let line = eol + 1;
  while (line < chars.length) {
    let stop = chars.indexOf("\n", line);
    if (stop < 0) stop = chars.length;
    let start = line;
    while (start < stop && chars[start] === " ") start += 1;
    if (start - line <= 3 && start < stop && chars[start] === c) {
      const k = runOf(chars, start);
      if (k >= run && chars.slice(start + k, stop).every((d) => d === " " || d === "\t" || d === "\r")) return stop;
    }
    line = stop + 1;
  }
  return chars.length;
}

// Just past the backtick run of exactly `run` closing the span at `i`.
function spanEnd(chars, i, run) {
  let j = i + run;
  while (j < chars.length) {
    const k = chars[j] === "`" ? runOf(chars, j) : 0;
    if (k === run) return j + k;
    j += Math.max(k, 1);
  }
  return null;
}

function enclosureEnd(chars, i) {
  const pair = ENCLOSURES.find(([o]) => o === chars[i]);
  if (!pair) return null;
  const [open, close] = pair;
  if (open === "'" && i > 0 && letterOrDigit(chars[i - 1])) return null;
  let depth = 0;
  for (let j = i + 1; j < chars.length; j += 1) {
    const c = chars[j];
    if (c === "\n") return null;
    if (c === close && (open !== "'" || !letterOrDigit(chars[j + 1]))) {
      if (depth === 0) return j;
      depth -= 1;
    } else if (c === open && open !== close) {
      depth += 1;
    }
  }
  return null;
}

function ultrathinkAt(chars, i) {
  const end = i + ULTRATHINK.length;
  if (end > chars.length) return false;
  for (let k = 0; k < ULTRATHINK.length; k += 1) {
    if (asciiLower(chars[i + k]) !== ULTRATHINK[k]) return false;
  }
  const joined = (c) => letterOrDigit(c) || (c !== undefined && "_-/\\".includes(c));
  const before = chars[i - 1];
  const dotOk = before === "." && chars[i - 2] === ".";
  const badBefore = before !== undefined
    && (joined(before) || "@$~=#?".includes(before) || (before === "." && !dotOk));
  const after = chars[end];
  const extension = after === "." && letterOrDigit(chars[end + 1]);
  const space = isWhitespace;
  let start = i;
  while (start > 0 && !space(chars[start - 1])) start -= 1;
  let stop = end;
  while (stop < chars.length && !space(chars[stop])) stop += 1;
  const url = chars.slice(start, stop).join("").includes("://");
  return !badBefore && !joined(after) && !extension && !url;
}

export function mentionsUltrathink(text) {
  const chars = Array.from(String(text ?? ""));
  let i = 0;
  while (i < chars.length) {
    const block = blockFenceEnd(chars, i);
    if (block !== null) {
      i = block;
      continue;
    }
    if (chars[i] === "`") {
      const run = runOf(chars, i);
      i = spanEnd(chars, i, run) ?? i + run;
      continue;
    }
    const end = enclosureEnd(chars, i);
    if (end !== null) {
      i = end + 1;
      continue;
    }
    if (ultrathinkAt(chars, i)) return true;
    i += 1;
  }
  return false;
}

export function ultrathinkEffort(text, efforts) {
  if (!mentionsUltrathink(text)) return null;
  return ["xhigh", "high", "medium", "low"].find((level) => (efforts ?? []).includes(level)) ?? null;
}

// The status line a keyword turn shows, null without the keyword: a one
// turn `/effort` winning, the raised level, the effort that stays, or the
// model taking none.
export function ultrathinkLine(text, { once, efforts, raised = null, sent = null, model = null, loaded = true }) {
  if (!mentionsUltrathink(text)) return null;
  if (once) return `ultrathink: /effort ${once} wins for this turn`;
  if (!loaded) return "ultrathink: no routes are loaded yet, so no effort is sent";
  const level = ultrathinkEffort(text, efforts);
  if (raised) return `ultrathink: effort ${raised} for this turn`;
  if (level && sent) return `ultrathink: effort stays ${sent}, at or above ${level}`;
  return `ultrathink: ${model ?? "this model"} takes no effort setting`;
}

// The word typed into a running turn raises the rest
// of that turn, so the steer carries the level: the keyword's, only when it
// ranks above the effort the turn runs at (`current`: its last `route`'s,
// else the candidate's configured one), else none.
export function steerEffort(text, { efforts, current = null }) {
  const level = ultrathinkEffort(text, efforts);
  return level && raisesEffort(level, current) ? level : null;
}

// The status line a steer's keyword shows (the terminal's `tui/app.rs`
// says the same words), null without the keyword.
// A CLI route (`claude_code`, `codex`) fixes its effort at launch, so the
// running turn keeps it and the next turn takes the level.
export const CLI_PROVIDERS = ["claude_code", "codex"];

export function ultrathinkSteerLine(text, { efforts, raised = null, current = null, model = null, loaded = true, provider = null, known = true }) {
  if (!mentionsUltrathink(text)) return null;
  if (!loaded) return "ultrathink: no routes are loaded yet, so no effort is sent";
  if (!known) return "ultrathink: this turn's effort is not known yet, so no effort is sent";
  const level = ultrathinkEffort(text, efforts);
  if (raised && CLI_PROVIDERS.includes(provider)) {
    return `ultrathink: ${provider} keeps its effort for this turn; the next turn runs at ${raised}`;
  }
  if (raised) return `ultrathink: asked for ${raised}`;
  if (level && current) return `ultrathink: effort stays ${current}, at or above ${level}`;
  return `ultrathink: ${model ?? "this model"} takes no effort setting`;
}

// The line when the server's `raised` route item arrives: the loop took the
// level, so the rest of the turn runs at it.
export function ultrathinkRaisedLine(level) {
  return `ultrathink: the rest of this turn runs at ${level}`;
}

// What a `route` item leaves in the picker, the next turn's choice (provider,
// model and effort together, never a mix). A raise is no pick, so a `raised`
// item leaves the picker alone (undefined); the final route of a raised turn
// reads as the turn's planned one (`planned`, the whole item), so the next
// turn posts the session's own effort on the candidate that carries it; any
// other route is its own trio. The chip, which shows what runs, takes a raised
// item's model and effort.
export function routePick(data, { planned = null, raisedTurn = false }) {
  if (data.raised) return undefined;
  const from = !data.planned && raisedTurn ? planned : data;
  if (!from?.model) return undefined;
  return { provider: from.provider ?? null, model: from.model, effort: from.effort ?? null };
}

// What the chip shows for a `route` item: a raised item's own model and
// effort while the turn runs (the picker is left alone), else the pick.
export function routeChip(data, pick) {
  if (data.raised) return { provider: data.provider ?? null, model: data.model, effort: data.effort ?? null };
  return pick ?? null;
}

// What each session's running turn runs on and at,
// from the turn's own `route` items (a raise logs one too), and nothing
// before its first one or after its `turn.done`, so a steer never compares
// against an earlier turn's level.
export class RunningTurns {
  #turns = new Map();

  route(id, data) {
    this.#turns.set(id, { effort: data.effort ?? null, provider: data.provider ?? null, model: data.model ?? null });
  }

  done(id) {
    this.#turns.delete(id);
  }

  get(id) {
    return this.#turns.get(id) ?? null;
  }
}

// Whether `level` ranks above `current` (none, or a word off the scale,
// ranks lowest).
export function raisesEffort(level, current) {
  return EFFORT_RANKS.indexOf(level) > EFFORT_RANKS.indexOf(current ?? "");
}

// The fields a turn posts beside its text: the picker's model and
// provider, then the effort, a one turn `/effort` first, else the
// picker's own; the keyword's level replaces it only when it ranks above
// the effort the turn would run at (that, else the candidate's
// `configured` one), and `ultrathink` is that raised level, the turn's
// alone.
export function turnFields(text, { choice, once, mode, efforts, configured = null }) {
  const sent = once || choice?.effort || null;
  const level = once ? null : ultrathinkEffort(text, efforts);
  const ultrathink = level && raisesEffort(level, sent ?? configured) ? level : null;
  return {
    model: choice?.model ?? null,
    provider: choice?.provider ?? null,
    effort: ultrathink ?? sent,
    mode: mode ?? null,
    ultrathink,
  };
}

// What a session command says with no session open.
const NO_SESSION = {
  model: "/model sets its model",
  preset: "/preset sets its model and effort",
  permissions: "/permissions sets its next turn's mode",
};

export function noSessionLine(command) {
  return `Open a session first: ${NO_SESSION[command]}`;
}

// `/permissions <mode>`: the server's own mode words, `ask`
// read as `default`; null for any other word.
export const PERMISSION_MODES = ["default", "plan", "acceptEdits", "dontAsk", "bypassPermissions", "auto", "ask"];

export function permissionsMode(word) {
  if (!PERMISSION_MODES.includes(word)) return null;
  return word === "ask" ? "default" : word;
}

// `/model <id> [effort]`: the picker row the id, alias or
// `provider/model` names, any case, with the effort when that model takes
// it; `{error}` in the terminal's words otherwise.
export function modelArgs(args, candidates, models = []) {
  const [name = "", level, extra] = String(args ?? "").trim().split(/\s+/);
  if (extra !== undefined) return { error: "/model <name> [effort]: one model and at most one effort" };
  const rows = pickerSections(candidates, models).flatMap((s) => s.rows);
  const want = name.toLowerCase();
  const hit = rows.find((r) => r.model.toLowerCase() === want
    || (r.alias && r.alias.toLowerCase() === want)
    || `${r.provider}/${r.model}`.toLowerCase() === want);
  if (!hit) {
    const names = [];
    for (const r of rows) {
      const known = names.find((n) => n.model === r.model);
      if (!known) names.push({ model: r.model, alias: r.alias ?? null });
      else known.alias ??= r.alias ?? null;
    }
    const list = names.map((n) => (n.alias ? `${n.model} (${n.alias})` : n.model)).join(", ");
    return { error: `Unknown model ${name}; this session can pick: ${list}` };
  }
  const efforts = hit.efforts ?? [];
  if (level && efforts.length === 0) return { error: `${hit.model} takes no effort setting` };
  if (level && !efforts.includes(level)) {
    return { error: `Unknown effort ${level}; ${hit.model} takes: ${efforts.join(", ")}` };
  }
  return { provider: hit.provider, model: hit.model, effort: level ?? null };
}

// The picker's presets (`GET /presets`): those of no capability
// or this session's, whose model a picker row offers, each with that
// row's provider.
export function presetRows(presets, sections, capability) {
  const rows = sections.flatMap((s) => s.rows);
  return (presets ?? []).flatMap((p) => {
    if (p.capability && p.capability !== capability) return [];
    const row = rows.find((r) => r.model === p.model);
    return row ? [{ name: p.name, provider: row.provider, model: p.model, effort: p.effort ?? null }] : [];
  });
}

// A row's quiet second column: the context window and the per million
// input and output dollars, whichever the catalog knows ("1M  $2/$10").
export function modelMeta(row) {
  const parts = [];
  const w = row?.context_window;
  if (typeof w === "number" && w > 0) {
    parts.push(w >= 1_000_000 ? `${+(w / 1_000_000).toFixed(2)}M` : `${Math.round(w / 1000)}K`);
  }
  const price = row?.price;
  if (typeof price?.input === "number" && typeof price?.output === "number") {
    parts.push(`$${+price.input.toFixed(2)}/$${+price.output.toFixed(2)}`);
    // DeepSeek bills twice its off-peak row in peak hours (`peak`).
    const peak = row?.peak;
    if (typeof peak?.input === "number" && typeof peak?.output === "number") {
      parts[parts.length - 1] += ` off-peak, $${+peak.input.toFixed(2)}/$${+peak.output.toFixed(2)} peak`;
    }
  }
  return parts.join("  ");
}

// The model chip's picker (`pickerSections`) drawn as one list, the route's candidates
// first and then each provider's other catalog models under its own
// heading, every row naming its window and price, the current one
// marked, and under whichever row is selected in the popover an effort
// row of pills from its own `efforts`. Picking a model with no efforts
// (`local`, Haiku 4.5) commits at once with a null effort; picking one
// with efforts only commits once a pill is chosen. `current` is
// `{provider, model, effort}`; `onPick(provider, model, effort)` fires
// once, right before the popover closes (the caller closes it, this
// module owns no popover lifecycle of its own: see `popovers.js`'s
// generic `openWith`). `routeInfo` is the
// composer's own `this.model`, `{name, provider, skipped}` off the last
// `route` event for this turn, optional, since a picker opened before
// any route has arrived has nothing to report. `models` is the
// route's `GET /routes` `models`, empty from a server that sends none.
export function buildModelPicker(candidates, current, onPick, routeInfo, models = [], presets = []) {
  const wrap = document.createElement("div");
  wrap.className = "popover model-picker";
  wrap.setAttribute("role", "menu");

  if (routeInfo?.name && routeInfo.name !== "no route yet") {
    wrap.appendChild(routeSection(routeInfo));
  }

  const sections = pickerSections(candidates, models);
  const all = sections.flatMap((s) => s.rows);
  const isPick = (c) => isCurrentPick(c, current);
  let selected = all.find(isPick) ?? all[0] ?? null;

  const list = document.createElement("div");
  list.className = "model-picker-candidates";
  const effortHost = document.createElement("div");
  effortHost.className = "model-picker-efforts";

  function renderEfforts() {
    effortHost.innerHTML = "";
    const efforts = selected?.efforts ?? [];
    if (efforts.length === 0) return;
    const row = document.createElement("div");
    row.className = "effort-row";
    row.setAttribute("role", "group");
    for (const effort of efforts) {
      const pill = document.createElement("button");
      pill.type = "button";
      pill.className = "effort-pill";
      pill.setAttribute("role", "menuitemradio");
      pill.textContent = effortLabel(effort);
      const isCurrent = isPick(selected) && effort === current?.effort;
      pill.setAttribute("aria-checked", String(isCurrent));
      if (isCurrent) pill.classList.add("selected");
      pill.tabIndex = 0;
      pill.addEventListener("click", () => onPick(selected.provider, selected.model, effort));
      row.appendChild(pill);
    }
    effortHost.appendChild(row);
  }

  // `presetRows`' presets head the list, a pick committing the
  // preset's model and effort at once.
  if (presets.length > 0) {
    const heading = document.createElement("div");
    heading.className = "model-picker-group";
    heading.textContent = "Presets";
    list.appendChild(heading);
    for (const preset of presets) {
      const row = document.createElement("button");
      row.type = "button";
      row.className = "menu-row model-picker-row model-picker-preset";
      row.setAttribute("role", "menuitemradio");
      row.tabIndex = 0;
      row.title = `${preset.model}${preset.effort ? ` at ${preset.effort}` : ""}`;
      const label = document.createElement("span");
      label.textContent = preset.name;
      const meta = document.createElement("span");
      meta.className = "model-picker-meta";
      meta.textContent = [modelDisplayName(preset.model), effortLabel(preset.effort)].filter(Boolean).join(" · ");
      row.append(label, meta);
      row.addEventListener("click", () => onPick(preset.provider, preset.model, preset.effort));
      list.appendChild(row);
    }
  }

  const rows = [];
  for (const section of sections) {
    if (section.rows.length === 0) continue;
    if (sections.length > 1 || presets.length > 0) {
      const heading = document.createElement("div");
      heading.className = "model-picker-group";
      heading.textContent = section.label;
      list.appendChild(heading);
    }
    for (const candidate of section.rows) rows.push(pickerRow(candidate));
  }

  function pickerRow(candidate) {
    const row = document.createElement("button");
    row.type = "button";
    row.className = "menu-row model-picker-row";
    row.setAttribute("role", "menuitemradio");
    const isCurrent = candidate === selected && isPick(candidate);
    row.setAttribute("aria-checked", String(isCurrent));
    if (isCurrent) row.classList.add("selected");
    row.tabIndex = 0;
    const mark = markElement(candidate.provider, candidate.model, 14);
    if (mark) row.appendChild(mark);
    const label = document.createElement("span");
    label.textContent = modelDisplayName(candidate.model);
    row.title = candidate.alias ? `${candidate.model} (${candidate.alias})` : candidate.model;
    row.appendChild(label);
    if (candidate.credits) {
      row.title += ": may bill usage credits";
      const credits = document.createElement("span");
      credits.className = "model-picker-credits";
      credits.textContent = "may bill usage credits";
      row.appendChild(credits);
    }
    const meta = modelMeta(candidate);
    if (meta) {
      const metaEl = document.createElement("span");
      metaEl.className = "model-picker-meta";
      metaEl.textContent = meta;
      row.appendChild(metaEl);
    }
    row.addEventListener("click", () => {
      selected = candidate;
      for (const r of rows) r.classList.toggle("selected", r === row);
      renderEfforts();
      if ((candidate.efforts ?? []).length === 0) {
        onPick(candidate.provider, candidate.model, null);
      } else {
        effortHost.querySelector(".effort-pill")?.focus();
      }
    });
    list.appendChild(row);
    return row;
  }

  // Keyboard: arrows move, Enter picks, across whichever row is on
  // screen right now: the candidate list always, the effort row only once
  // a candidate with efforts is selected. Queried fresh on every key press
  // (`renderEfforts` replaces the effort row's own DOM on each candidate
  // click), rather than a stale list captured once at build time.
  wrap.addEventListener("keydown", (e) => {
    const items = Array.from(wrap.querySelectorAll('[role^="menuitem"]'));
    const focusIndex = items.indexOf(document.activeElement);
    if (e.key === "ArrowDown" || e.key === "ArrowRight") {
      e.preventDefault();
      const next = items[(focusIndex + 1 + items.length) % items.length] ?? items[0];
      next.focus();
    } else if (e.key === "ArrowUp" || e.key === "ArrowLeft") {
      e.preventDefault();
      const next = items[(focusIndex - 1 + items.length) % items.length] ?? items[0];
      next.focus();
    } else if (e.key === "Enter" && focusIndex >= 0) {
      e.preventDefault();
      items[focusIndex].click();
    }
  });

  renderEfforts();
  wrap.append(list, effortHost);
  // Opens with the current candidate already focused, so an arrow key works
  // right away with no click needed first.
  queueMicrotask(() => wrap.querySelector(".model-picker-row.selected")?.focus());
  return wrap;
}

// "the model chip's popover ... also shows the route
// and the skipped candidates". A quiet, sans header above the candidate
// list rather than a new popover of its own, matching the picker's own
// `.menu-row` and `.slash-desc` ink so it reads as context, not a control.
function routeSection(routeInfo) {
  const section = document.createElement("div");
  section.className = "model-picker-route";
  const routed = document.createElement("p");
  routed.className = "model-picker-route-line";
  routed.textContent = `Routed to ${modelDisplayName(routeInfo.name)}`;
  section.appendChild(routed);
  for (const skip of routeInfo.skipped ?? []) {
    const row = document.createElement("p");
    row.className = "model-picker-skipped-line";
    const name = skip.model ? modelDisplayName(skip.model) : skip.provider ?? "a candidate";
    row.textContent = skip.reason ? `Skipped ${name}: ${skip.reason}` : `Skipped ${name}`;
    section.appendChild(row);
  }
  section.appendChild(hairline());
  return section;
}

function hairline() {
  const hr = document.createElement("div");
  hr.className = "popover-hairline";
  return hr;
}

export function readBase64(file) {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result).split(",")[1] ?? "");
    reader.onerror = () => reject(reader.error);
    reader.readAsDataURL(file);
  });
}

function nameLabel(name) {
  const label = document.createElement("span");
  label.className = "attach-name";
  label.textContent = name;
  return label;
}

function removeButton(label, onClick) {
  const b = document.createElement("button");
  b.type = "button";
  b.className = "attach-remove";
  b.setAttribute("aria-label", label);
  b.title = label;
  b.textContent = "×";
  b.addEventListener("click", onClick);
  return b;
}

function iconButton(name, label) {
  const b = document.createElement("button");
  b.type = "button";
  b.setAttribute("aria-label", label);
  b.title = label;
  b.appendChild(svgIcon(name));
  return b;
}

// A small dropdown row, the same shape popovers.js's own `menuRow` builds
// (duplicated rather than imported: `popovers.js` does not export it, and
// this module already keeps its own icon set the same way `sidebar.js` and
// `popovers.js` each do).
function menuRow(icon, label, shortcut, onClick) {
  const row = document.createElement("button");
  row.type = "button";
  row.className = "menu-row";
  row.appendChild(svgIcon(icon));
  const l = document.createElement("span");
  l.textContent = label;
  row.appendChild(l);
  if (shortcut) {
    const s = document.createElement("span");
    s.className = "menu-shortcut";
    s.textContent = shortcut;
    row.appendChild(s);
  }
  if (onClick) row.addEventListener("click", onClick);
  return row;
}

// The chip's label for a mode: `MODES`' own `chip`,
// `Don't ask` for `dontAsk`, and `Ask` for anything unknown.
// The permission chip for a route's provider and the mode a turn would
// send. The `claude_code` route
// honours the mode: `turn.rs`'s `configure_claude_code` runs the CLI with
// that turn's mode as its `--permission-mode`, under the same cap as the
// own loop, and its bridge parks a call here as any other route does. The
// `codex` route maps it onto `codex exec`'s flags (`codex.rs`'s
// `exec_mode_args`): Codex never asks the person, so the title says what
// each mode guarantees there: every mode but Auto routes approvals to the
// person (`approvals_reviewer="user"`), so nothing approves a step out of
// the sandbox, while Auto's reviewer may approve one.
const CODEX_WORDS = {
  default: "Codex runs read only and nothing can approve a way out",
  plan: "Codex runs read only and nothing can approve a way out",
  dontAsk: "Codex runs read only and nothing can approve a way out",
  auto: "Codex's own reviewer approves or denies each step out of the workspace-write sandbox",
  acceptEdits:
    "Codex writes in the folder, temp folders and any extra writable roots its config names, and nothing can approve a way out",
  bypassPermissions: "Codex runs with no sandbox, only when this session's sandbox is unconfined",
};

export function permissionChip(provider, mode) {
  if (provider === "codex") {
    const label = mode === "auto" ? "Auto (Codex)" : permissionModeLabel(mode);
    return {
      label,
      disabled: false,
      title: `${label}: ${CODEX_WORDS[mode] ?? CODEX_WORDS.default}. Choose the mode for the next turn`,
    };
  }
  const known = MODES.find((m) => m.value === mode);
  const words = mode === "dontAsk" ? "nothing asks, anything not allowed is refused" : (known ?? MODES[0]).desc;
  return {
    label: permissionModeLabel(mode),
    disabled: false,
    title: `${permissionModeLabel(mode)}: ${words}. Choose the mode for the next turn`,
  };
}

function permissionModeLabel(mode) {
  if (mode === "dontAsk") return "Don't ask";
  return (MODES.find((m) => m.value === mode) ?? MODES[0]).chip;
}

// "14:30" for a reset within a day, "Thu 14:30" further out.
function resetTime(secs) {
  const at = new Date(secs * 1000);
  const time = at.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", hour12: false });
  if (secs - Date.now() / 1000 < 24 * 3600) return time;
  return `${at.toLocaleDateString([], { weekday: "short" })} ${time}`;
}

// The provider's own window names, in words.
function windowLabel(w) {
  const names = {
    five_hour: "5-hour limit",
    seven_day: "Weekly limit",
    seven_day_opus: "Weekly Opus limit",
    seven_day_sonnet: "Weekly Sonnet limit",
    requests: "Request limit",
    tokens: "Token limit",
    "input-tokens": "Input token limit",
    "output-tokens": "Output token limit",
  };
  if (typeof w !== "string" || !w) return "Usage limit";
  return names[w] ?? `${w.replace(/[_-]+/g, " ").replace(/^./, (c) => c.toUpperCase())} limit`;
}

// The banner's sentence for a limit near or hit. A subscription CLI's limit
// is its plan's usage cap; any other provider's is an API rate limit.
function bannerText(limit) {
  const resets = typeof limit.resets_at === "number" ? `, resets at ${resetTime(limit.resets_at)}` : "";
  const plan = limit.provider === "claude_code" || limit.provider === "codex";
  if (limit.status === "rejected") return `${plan ? "Usage" : "Rate"} limit reached${resets}`;
  const used = typeof limit.utilization === "number" ? ` (${Math.round(limit.utilization * 100)}% used)` : "";
  return `Approaching ${plan ? "usage" : "rate"} limit${used}${resets}`;
}

// One tooltip line per provider limit: "5-hour limit 98% used, resets at
// 14:30"; a lifted or bare limit still says what it knows. Each other
// window the provider reported (`windows`, the claude CLI's weekly share
// beside its five-hour one) adds a line of its own.
function limitLine(limit) {
  if (!limit || typeof limit !== "object") return null;
  const label = windowLabel(limit.window);
  const resets = typeof limit.resets_at === "number" ? `, resets at ${resetTime(limit.resets_at)}` : "";
  const others = Object.entries(limit.windows && typeof limit.windows === "object" ? limit.windows : {})
    .filter(([w, u]) => w !== limit.window && typeof u === "number")
    .map(([w, u]) => `${windowLabel(w)} ${Math.round(u * 100)}% used`);
  const used = typeof limit.utilization === "number" ? ` ${Math.round(limit.utilization * 100)}% used` : "";
  const left = !used && typeof limit.remaining === "number" ? ` ${limit.remaining} left` : "";
  const line = limit.status === "rejected" ? `${label} reached${resets}` : `${label}${used}${left}${resets}`;
  return [line, ...others].join("\n");
}

// The context usage ring: a 16px SVG
// circle, the filled arc in `--info` (the same ink the usage popover's own
// bar already uses), the unfilled track in `--line-strong-2` (the composer
// row's own control-edge colour, tokens.css) so it clears the 3:1 floor a
// non-text graphic needs against `--field` in both themes.
function ringIcon(pct) {
  const size = 16;
  const r = 6;
  const c = 2 * Math.PI * r;
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", `0 0 ${size} ${size}`);
  svg.setAttribute("width", String(size));
  svg.setAttribute("height", String(size));
  svg.setAttribute("aria-hidden", "true");
  svg.classList.add("context-ring");
  const track = document.createElementNS(svg.namespaceURI, "circle");
  track.setAttribute("cx", String(size / 2));
  track.setAttribute("cy", String(size / 2));
  track.setAttribute("r", String(r));
  track.setAttribute("fill", "none");
  track.setAttribute("stroke", "var(--line-strong-2)");
  track.setAttribute("stroke-width", "2");
  const fill = document.createElementNS(svg.namespaceURI, "circle");
  fill.setAttribute("cx", String(size / 2));
  fill.setAttribute("cy", String(size / 2));
  fill.setAttribute("r", String(r));
  fill.setAttribute("fill", "none");
  fill.setAttribute("stroke", "var(--info)");
  fill.setAttribute("stroke-width", "2");
  fill.setAttribute("stroke-linecap", "round");
  fill.setAttribute("stroke-dasharray", `${c}`);
  fill.setAttribute("stroke-dashoffset", `${c * (1 - pct / 100)}`);
  fill.setAttribute("transform", `rotate(-90 ${size / 2} ${size / 2})`);
  svg.append(track, fill);
  return svg;
}

function svgIcon(name) {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("width", "16");
  svg.setAttribute("height", "16");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.5");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  const paths = {
    plus: '<path d="M8 3v10M3 8h10"/>',
    mic: '<rect x="5.5" y="1.5" width="5" height="8" rx="2.5"/><path d="M3 7.5a5 5 0 0 0 10 0M8 12.5v2M5.5 14.5h5"/>',
    "chevron-down": '<path d="M4 6l4 4 4-4"/>',
    "arrow-up": '<path d="M8 12.5V3.5M4 7l4-4 4 4"/>',
    waveform: '<path d="M2 8h1.5l1-3 2 6 1.5-8 1.5 8 2-6 1 3H14"/>',
    gauge: '<path d="M2.5 12.5a5.5 5.5 0 0 1 11 0"/><path d="M8 12.5 10.5 7"/>',
    file: '<path d="M9 1.5H4.5a1 1 0 0 0-1 1v11a1 1 0 0 0 1 1h7a1 1 0 0 0 1-1V5L9 1.5z"/><path d="M9 1.5V5h3.5"/>',
    stop: '<rect x="4" y="4" width="8" height="8" rx="1.5" fill="currentColor" stroke="none"/>',
    close: '<path d="M4.5 4.5l7 7M11.5 4.5l-7 7"/>',
    branch: '<circle cx="4" cy="3" r="1.6"/><circle cx="4" cy="13" r="1.6"/><circle cx="12" cy="6" r="1.6"/><path d="M4 4.6V11.4M4 8a5 5 0 0 0 6.5-2.6"/>',
    pr: '<circle cx="4" cy="3" r="1.6"/><circle cx="4" cy="13" r="1.6"/><path d="M4 4.6V11.4"/><path d="M4 6.5h5.5a2 2 0 0 0 2-2V3"/>',
  };
  svg.innerHTML = paths[name] ?? "";
  return svg;
}

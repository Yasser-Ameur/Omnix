// Wires the regions together (ui/README.md names which module owns which
// mount point): pick a session (or create one), stream its events into the
// transcript, status line and approval card, and send what the user types.
// Every region renders its own DOM from data; this module only wires them.

import * as api from "./api.js";
import { TitleBar } from "./titlebar.js";
import { isModKey } from "./settings-model.js";
import { confirmOpenFolder, isLinkCardOpen } from "./links.js";
import { Sidebar } from "./sidebar.js";
import { Header } from "./header.js";
import { Transcript, openExternalLink, parseMarkdownBlocks, renderMarkdownBlock } from "./transcript.js";
import { ApprovalCard } from "./approval.js";
import { StatusLine } from "./status.js";
import {
  Composer,
  buildModelPicker,
  buildModePicker,
  isCurrentPick,
  mentionsUltrathink,
  modelArgs,
  noSessionLine,
  permissionsMode,
  PERMISSION_MODES,
  pickerSections,
  presetRows,
  readBase64,
  CLI_PROVIDERS,
  routeChip,
  routePick,
  RunningTurns,
  steerEffort,
  turnFields,
  ultrathinkLine,
  ultrathinkRaisedLine,
  ultrathinkSteerLine,
} from "./composer.js";
import { RightColumn, panel } from "./rightcol.js";
import { Settings } from "./settings.js";
import { Popovers } from "./popovers.js";
import { flash } from "./notice.js";
import { installMods, modsSessionChanged, onModFrame } from "./mods.js";
import { NoticesList } from "./notices.js";
import { reasonOf, rowTitle } from "./rename.js";
import { scrollToSeq, tagSeq } from "./search.js";
import { ReadMarker, cacheHit, openUsageDialog } from "./sidebar-state.js";
import { errorShape, versionLabel } from "./items.js";
import { StreamKeeper } from "./streams.js";
import { emitPluginItem, lastTranscriptLine, loadPlugins, mountChatSlots, pluginWants, setPluginHooks, transcriptAppend } from "./plugins.js";
import { watchMainNarrow } from "./main-narrow.js";
import { confirmUnconfined, parseSandboxMode, sandboxChip, sandboxNotice } from "./sandbox.js";
import { SessionHistory } from "./history.js";
import { exportName, saveMarkdown, transcriptMarkdown } from "./share.js";
import { askNewSession } from "./new-session.js";
import { confirmResume, resumeFresh } from "./resume.js";
import { GoalBar, runTrackCommand } from "./goals.js";
import { onChildResults, refreshCompareCards, setRowLookup } from "./agents.js";
import { ShellLines } from "./shell.js";
import { drawStartUsage, setStartUsageRange, setStartUsageView, startUsageOn, startUsageRange, startUsageView, nextMidnight, recordLedger, transcriptEmpty, withLedger } from "./start-usage.js";

const els = {
  shell: document.getElementById("shell"),
  titlebar: document.getElementById("titlebar"),
  sidebar: document.getElementById("sidebar"),
  main: document.getElementById("main"),
  header: document.getElementById("header"),
  transcript: document.getElementById("transcript"),
  approval: document.getElementById("approval-card"),
  composer: document.getElementById("composer"),
  rightcol: document.getElementById("rightcol"),
  settingsPage: document.getElementById("settings-page"),
  popovers: document.getElementById("popovers"),
};

// The right column hides while #main has no room beside it.
watchMainNarrow(els.main, els.shell, els.rightcol, () => rightcol.close());

// The usage panel, over the empty transcript. It shows while the
// session has drawn nothing (no session open, or one with no items yet; the
// plugin chat slot every session mounts does not count) and the setting is
// on; a settings change redraws it, and so does the next reset ahead.
const startUsage = document.createElement("section");
startUsage.id = "start-usage";
startUsage.setAttribute("aria-label", "Usage");
startUsage.hidden = true;
// Before the composer in the tab order, right after the transcript.
els.main.insertBefore(startUsage, els.transcript.nextSibling);
let startUsageTimer = null;
// The rows are the sidebar's: `session.list` carries every session the
// server holds, archived ones included, and `sidebar.refresh` merges in the
// archived list, so no read of its own is needed. `withLedger` adds back the
// sessions this browser saw and the server has since deleted.
// A fault in the panel (a corrupt stored ledger, say) is logged and goes no
// further: it runs from the firehose row handlers.
function paintStartUsage() {
  try {
    paintStartUsageNow();
  } catch (err) {
    console.error(err);
  }
}
// The ledger records the sidebar's rows whatever screen shows, so a session
// worked in another view and then deleted keeps its last totals. Called
// whenever a row changes and before one is dropped.
function recordUsage() {
  clearTimeout(recordTimer);
  recordTimer = null;
  try {
    recordLedger(sidebar.lastRows, Date.now() / 1000);
  } catch (err) {
    console.error(err);
  }
}
// A burst of row changes writes once: the first change starts a 300 ms timer
// (leading, not trailing) that flushes the ledger, and a flush runs at once
// before a row is dropped, on a snapshot and on page hide.
let recordTimer = null;
function recordUsageSoon() {
  recordTimer ??= setTimeout(recordUsage, 300);
}
window.addEventListener("pagehide", recordUsage);
function paintStartUsageNow() {
  clearTimeout(startUsageTimer);
  if (!transcriptEmpty(els.transcript)) {
    startUsage.hidden = true;
    return;
  }
  const next = drawStartUsage(startUsage, withLedger(sidebar.lastRows, Date.now() / 1000), {
    on: startUsageOn(),
    range: startUsageRange(),
    view: startUsageView(),
    onRange: (range) => {
      setStartUsageRange(range);
      paintStartUsage();
    },
    onView: (view) => {
      setStartUsageView(view);
      paintStartUsage();
    },
  });
  // At the next reset ahead or the next local midnight, whichever is first.
  const at = Math.min(next ?? Infinity, nextMidnight(Date.now() / 1000));
  startUsageTimer = setTimeout(paintStartUsage, Math.min((at - Date.now() / 1000) * 1000 + 500, 2 ** 31 - 1));
}
new MutationObserver(paintStartUsage).observe(els.transcript, { childList: true, subtree: true });
document.addEventListener("omnix:start-usage", paintStartUsage);

const approval = new ApprovalCard(els.approval);
// `StatusLine` keeps no element of its own and is constructed with none.
const status = new StatusLine();

const rightcol = new RightColumn(els.rightcol, els.shell, {
  onSelectSession: (id) => selectSession(id),
  onOpenChange: (isOpen) => header.setRightColActive(isOpen),
  onDiffOpenChange: (isOpen) => header.setDiffActive(isOpen),
  onTerminalOpenChange: (isOpen) => header.setTerminalActive(isOpen),
});

const header = new Header(els.header, {
  // The header's own diff icon toggles the pane (matching the Claude desktop app's icon cluster),
  // rather than only ever opening it: a second click on an already open
  // pane closes it, the same as the browser icon's onToggleRightCol below.
  onOpenDiff: () => {
    if (rightcol.diffPane.isOpen) rightcol.diffPane.close();
    else rightcol.diffPane.open(transcript.getFilesChanged());
  },
  onToggleRightCol: () => rightcol.toggle(),
  onToggleSidebar: () => toggleSidebar(),
  onToggleTerminal: () => rightcol.toggleTerminal(),
  onRename: (id, title) => renameSession(id, title),
  onFork: (id) => forkSession(id, null),
  // A switch, or a checkout by the agent or in the terminal: the diff bar
  // names the branch git says now.
  onBranch: (branch) => {
    currentBranch = branch;
    if (transcript.totals.files > 0) composer.setDiffBar({ ...transcript.totals }, branch, currentProjectName);
  },
  onDelete: (id) => {
    const row = sidebar.lastRows.find((r) => r.id === id);
    if (row) sidebar.confirmDelete(row);
  },
  onShare: (how) => shareSession(activeSessionId, how),
  // Pin, Archive and Usage in the title's menu.
  onSetFlag: (id, verb) => setSessionFlag(id, verb),
  onUsage: (id) => showUsage(id),
});

// The column's own default-open state, applied once
// both it and `header` exist (its `onOpenChange` callback above reaches
// into `header`, which is not constructed until this point).
rightcol.applyInitialOpenState();

const transcript = new Transcript(els.transcript, (totals) => {
  // The branch bar above the composer (`setDiffBar`) is the one place
  // the "+N -N" totals show.
  composer.setDiffBar(totals, currentBranch, currentProjectName);
  rightcol.diffPane.refresh(transcript.getFilesChanged());
});

// A user message's "Fork from here", and the fork marker's
// link back to its source (nothing when the source was deleted since).
els.transcript.addEventListener("omnix:fork-from", (e) => {
  if (activeSessionId) forkSession(activeSessionId, e.detail);
});
// A deleted source is information, not a failure: said in neutral ink, and
// its title in every Forked from line becomes plain text.
els.transcript.addEventListener("omnix:open-session", (e) => {
  const id = e.detail.id;
  if (sidebar.hasRow(id)) {
    selectSession(id);
    return;
  }
  unlinkSource(id);
  flash("The session this was forked from was deleted");
});

function unlinkSource(id) {
  // The pages held behind Load earlier messages too.
  const roots = [els.transcript, ...(transcript.earlierLines ?? [])];
  const links = roots.flatMap((root) => [...root.querySelectorAll(`.notice-link[data-source="${CSS.escape(id)}"]`)]);
  for (const link of links) {
    link.replaceWith(link.textContent);
  }
}

// A row of the transcript's changed-files card opens that file in the diff
// pane, the way a file row in Claude desktop's card does.
// A file row's diff shows in one place: the Review pane when the window
// has room for the right column beside the transcript, else inline under
// the row (the transcript reads `shown`).
els.transcript.addEventListener("omnix:open-diff-file", (e) => {
  if (!rightcol.hasRoomForPane()) return;
  // The pane's row for the same file, which may carry another spelling
  // of its path (`fileKey`).
  const files = transcript.getFilesChanged();
  rightcol.diffPane.open(files);
  rightcol.diffPane.select(files.find((f) => f.key === e.detail.key)?.path ?? e.detail.path);
  e.detail.shown = true;
});

// `!` lines run in the session's own terminal (`shell.js`); the
// running line shows as the composer's hint and, on its own session, as a
// running card until its `shell` item lands.
const shellLines = new ShellLines({
  api,
  onChange: (running) => {
    // The hint and Esc to stop belong to the session that runs the line.
    composer.setShellRunning(running?.sessionId === activeSessionId ? running : null);
    if (running?.sessionId === activeSessionId) transcript.showShellRunning(running.command);
    else if (!running) transcript.clearShellRunning();
  },
});

const composer = new Composer(els.composer, {
  onSend: (text, attachments) => sendAfterResumeCheck(text, attachments),
  onShell: (command) => shellLines.run(activeSessionId, command),
  onStopShell: () => shellLines.stop(),
  onSteer: (text) => steerText(activeSessionId, text),
  onQueue: (item) => queueMessage(activeSessionId, item),
  onOpenDiffPane: () => rightcol.diffPane.open(transcript.getFilesChanged()),
  onOpenUsagePopover: (anchor) => {
    // `popovers.js` reads the session's own log for the latest `usage`
    // and `route` items itself, so this only passes which session.
    popovers.openUsagePopover(anchor, activeSessionId, null);
  },
  // `routeInfo`: the composer's own last-route
  // state, passed straight through to `buildModelPicker` so the popover can
  // show this turn's route and skipped candidates; this module has no other
  // copy of the route's `skipped` list to hand it (`GET /routes"` only
  // carries the general candidate table).
  onOpenModelPicker: (anchor, routeInfo) => openModelPicker(anchor, routeInfo),
  // The mode chip's own popover, the model chip's
  // exact pattern.
  onOpenModePicker: (anchor, currentMode) => openModePicker(anchor, currentMode),
  // A Stop control during a running turn. There was no
  // caller of `api.abort` anywhere in the client before this; the server
  // route (`POST /sessions/{id}/abort`, docs/omnix.md 4.10) already stops the turn
  // after the current tool call in both Tauri and dev mode, since `api.js`'s
  // `abort` already dispatches to `invoke("abort", ...)` or the dev POST.
  onAbort: () => {
    if (!activeSessionId) return;
    stopping.add(activeSessionId);
    api.abort(activeSessionId).catch((err) => console.error("abort failed", err));
  },
  // `/search`, `/pin` and the rest, and the wait banner's
  // Try now (also `/continue`).
  onSearch: (words) => sidebar.search(words ?? ""),
  onSetFlag: (verb) => {
    if (activeSessionId) setSessionFlag(activeSessionId, verb);
  },
  onUsage: () => {
    if (activeSessionId) showUsage(activeSessionId);
  },
  onContinue: () => {
    if (!activeSessionId) return;
    api.continueWait(activeSessionId).catch((err) => flash(`The wait could not be ended: ${err.reason ?? err}`));
  },
  // `/compact` asks the server to compact now; the
  // `compaction` item it logs draws the line, a refusal says why.
  onNotice: (text) => flash(text),
  // The terminal's `/mode`, `/rewind` and `/copy`.
  onMode: (word) => setTurnMode(word),
  // `/permissions <mode>`, `/model <id> [effort]` and `/preset`.
  onPermissions: (word) => setPermissions(word),
  onModelArgs: (args) => setModelArgs(args),
  onPreset: (name, anchor) => {
    if (!activeSessionId) flash(noSessionLine("preset"));
    else if (name) pickPreset(name);
    else openModelPicker(anchor, composer.model);
  },
  // `/rewind [n]`, the terminal's rewind of the conversation: a fork of
  // this session before your nth last message (1 by default), its text
  // back in the composer, as Fork from here does; the files a turn changed
  // go back with `/undo`.
  onRewind: (args) => activeSessionId && forkBefore("rewind", args ? Number(args) : 1),
  onCopy: (args) => copyReply(args),
  // The terminal's `/effort <level>` and `/notify on|off`.
  onEffort: (level) => setEffort(level),
  onNotify: (arg) => setNotify(arg),
  // The terminal's other commands, on the
  // routes the desktop's own controls use.
  onUndo: (redo) => {
    const refused = transcript.undoCards.undoLatest(redo);
    if (refused) flash(refused);
  },
  onFork: async (args) => {
    if (!activeSessionId) return;
    if (!args) return forkSession(activeSessionId, null);
    await forkBefore("fork", Number(args));
  },
  onResume: (args) => {
    if (!args) {
      flash("/resume needs a session id");
      return;
    }
    if (!sidebar.hasRow(args)) {
      flash(`No session ${args}`);
      return;
    }
    selectSession(args);
  },
  onOpenSettings: (section) => openSettings(section),
  // `/status` reads the row's sandbox, its reason after it.
  onStatus: () => {
    if (!activeSessionId) return;
    const sandbox = sidebar.lastRows.find((r) => r.id === activeSessionId)?.sandbox;
    const chip = sandboxChip(sandbox);
    flash(chip ? `Sandbox: ${chip.text}${sandbox.reason ? `. ${sandbox.reason}` : ""}` : "This server reports no sandbox");
  },
  // `/sandbox <mode>`, `unconfined` confirmed first; the
  // row the switch changes redraws the header's chip.
  onSandbox: (args) => {
    if (!activeSessionId) return;
    const id = activeSessionId;
    const mode = parseSandboxMode(args);
    if (!mode) {
      const shown = sandboxChip(sidebar.lastRows.find((r) => r.id === id)?.sandbox);
      flash(`${shown ? `Sandbox: ${shown.text}. ` : ""}/sandbox read-only, workspace-write or unconfined`);
      return;
    }
    const run = async () => {
      try {
        const { sandbox } = await api.setSandbox(id, mode);
        flash(sandboxNotice(sandbox));
      } catch (err) {
        flash(`Could not switch the sandbox: ${reasonOf(err)}`, { error: true });
      }
    };
    if (mode === "unconfined") confirmUnconfined(run);
    else run();
  },
  // `/new [--worktree]` opens the new session
  // form; `/goal`, `/loop`, `/best-of` and `/apply` are server calls whose
  // outcome is said in a flash.
  onTrack: async (name, args) => {
    if (name === "new") {
      const cwd = activeSessionId ? sessionCwd(activeSessionId) : null;
      createSession(cwd, { worktree: /(^|\s)--worktree(\s|$)/.test(args ?? "") }).catch((err) =>
        flash(`Could not start a session: ${reasonOf(err)}`, { error: true }),
      );
      return;
    }
    try {
      flash(await runTrackCommand(name, args, activeSessionId));
    } catch (err) {
      flash(`/${name}: ${reasonOf(err)}`, { error: true });
    }
    const row = sidebar.lastRows.find((r) => r.id === activeSessionId);
    if (row) goalBar.update(row);
  },
  onCompact: async () => {
    if (!activeSessionId) return;
    try {
      const { compacted } = await api.compactSession(activeSessionId);
      if (!compacted) flash("Nothing to compact yet");
    } catch (err) {
      flash(`Could not compact: ${reasonOf(err)}`, { error: true });
    }
  },
});

// The goal bar and loops strip above the field,
// and the child cards drawn again once a result says more about a child.
const goalBar = new GoalBar(composer.trackEl, { flash });
onChildResults(() => rightcol.renderCards());
setRowLookup((id) => sidebar.lastRows.find((r) => r.id === id) ?? null);

const popovers = new Popovers(els.popovers, {
  onOpenSettings: (section) => openSettings(section),
  // The account menu's own "Usage" row 
  // reopens the same usage popover `openUsagePopover` already builds,
  // anchored under the account menu instead of the composer's usage chip.
  getActiveSessionId: () => activeSessionId,
  getVersion: () => versionLabel(sidebar.health),
});

const sidebar = new Sidebar(els.sidebar, {
  onSelect: (id) => selectSession(id),
  onNewSession: (cwd) => createSession(cwd),
  onOpenFolder: () => openFolder(),
  onOpenSettings: () => openSettings(),
  onOpenAccountMenu: (anchor) => popovers.openAccountMenu(anchor),
  onRename: (id, title) => renameSession(id, title),
  onFork: (id) => forkSession(id, null),
  onDelete: (id, force, discard) => deleteSession(id, force, discard),
  // Pin, Archive and Usage in a row's menu, and a search
  // hit.
  onSetFlag: (id, verb) => setSessionFlag(id, verb),
  onUsage: (id) => showUsage(id),
  onOpenHit: (id, seq) => openHit(id, seq),
});

// The open session is read once its transcript's foot
// shows in a visible window, for every client (`POST .../read`).
const readMarker = new ReadMarker((id, seq) => api.markRead(id, seq));

function footShows() {
  return transcript.pinnedToBottom && document.visibilityState === "visible";
}

function noteRead() {
  if (activeSessionId) readMarker.seen(activeSessionId, drawnSeq.get(activeSessionId) ?? 0, footShows());
}

els.transcript.addEventListener("scroll", noteRead);
document.addEventListener("visibilitychange", noteRead);

const FLAG_WORDS = { archive: "archived", unarchive: "unarchived", pin: "pinned", unpin: "unpinned" };

// Pin, unpin, archive or unarchive: the firehose's row redraws the list.
async function setSessionFlag(id, verb) {
  try {
    await api.setSessionFlag(id, verb);
  } catch (err) {
    flash(`The session could not be ${FLAG_WORDS[verb] ?? verb}: ${err.reason ?? err}`);
  }
}

// The Usage table of `GET /sessions/{id}/usage`.
async function showUsage(id) {
  try {
    const body = await api.sessionUsage(id);
    const row = sidebar.lastRows.find((r) => r.id === id);
    openUsageDialog(body, row ? rowTitle(row) : null);
  } catch (err) {
    flash(`The session's usage could not be read: ${err.reason ?? err}`);
  }
}

// A search hit: its session opens, scrolled to the hit's item, the
// earlier lines a long replay held back loaded until it shows (bounded).
async function openHit(id, seq) {
  await selectSession(id);
  if (activeSessionId !== id || typeof seq !== "number") return;
  for (let tries = 0; tries < 64; tries += 1) {
    if (scrollToSeq(els.transcript, seq)) {
      transcript.pinnedToBottom = false;
      return;
    }
    const more = els.transcript.querySelector(".load-earlier");
    if (!more) return;
    more.click();
  }
}

const settings = new Settings(els.settingsPage, {
  onClose: () => {},
  getState: () => ({
    sessionRow: sidebar.lastRows.find((r) => r.id === activeSessionId) ?? null,
    sessions: sidebar.lastRows,
    health: sidebar.health,
  }),
});

const titlebar = new TitleBar(els.titlebar, {
  onToggleSidebar: () => toggleSidebar(),
  onToggleRightCol: () => rightcol.toggle(),
  onCloseRightCol: () => rightcol.close(),
  onOpenSettings: (section) => openSettings(section),
  onNewSession: () => newSessionHere(),
  onCloseSession: () => closeSessionView(),
  onOpenFolder: () => openFolder(),
  onBack: () => stepHistory(sessionHistory.back()),
  onForward: () => stepHistory(sessionHistory.forward()),
  getVersion: () => versionLabel(sidebar.health),
});

// Back and Forward walk the sessions opened in this
// window; any other open drops what lay ahead.
const sessionHistory = new SessionHistory();
let steppingHistory = false;

function stepHistory(id) {
  if (!id) return;
  steppingHistory = true;
  selectSession(id).finally(() => {
    steppingHistory = false;
  });
}

function noteHistory(id) {
  if (!steppingHistory) sessionHistory.visit(id);
  titlebar.setHistory(sessionHistory.canBack, sessionHistory.canForward);
}

document.addEventListener("keydown", (e) => {
  if (!e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return;
  if (e.key === "ArrowLeft" && sessionHistory.canBack) {
    e.preventDefault();
    stepHistory(sessionHistory.back());
  } else if (e.key === "ArrowRight" && sessionHistory.canForward) {
    e.preventDefault();
    stepHistory(sessionHistory.forward());
  }
});

// The header's More menu: the session's transcript as Markdown, read from
// its log, copied or saved to a file.
async function shareSession(id, how) {
  if (!id) return;
  try {
    const row = sidebar.lastRows.find((r) => r.id === id);
    const title = row?.title || row?.capability || id;
    const text = transcriptMarkdown(await api.readLog(id), title);
    if (how === "copy") {
      await navigator.clipboard.writeText(text);
      flash("Copied the transcript as Markdown");
    } else {
      saveMarkdown(text, exportName(row?.title, id));
      flash("Saved the transcript to your downloads");
    }
  } catch (err) {
    flash(`Could not share the transcript: ${reasonOf(err)}`, { error: true });
  }
}

const lastTurnBySession = new Map();
const cwdBySession = new Map();
let activeSessionId = null;
// What a plugin frame may ask of the page, each
// answered by the core's own path (docs/omnix.md 4.17).
const activeForPlugins = () => (activeSessionId ? { id: activeSessionId, cwd: sessionCwd(activeSessionId) } : null);
setPluginHooks({
  openSession: async (id) => {
    if (!sidebar.hasRow(id)) throw new Error("that session is not in the list");
    await selectSession(id);
  },
  activeSession: activeForPlugins,
  composerSet: (text, from) => composer.pluginDraft(text, from),
  // The header's own toggle, so the person's rule for a narrow window holds.
  toggleColumn: () => rightcol.toggle(),
});
// Each session's composer draft while another is on screen.
const drafts = new Map();
// steering. Per session: the messages queued while its turn runs
// (`{text, attachments}`, oldest first), the steers posted but not logged
// yet (`{text, el}`, `el` its "Steering" card), and the sessions a Stop was
// pressed on whose turn has not ended yet: a stopped turn hands its queue
// and untaken steers back to the composer instead of sending them.
const queuedBySession = new Map();
const pendingSteers = new Map();
const stopping = new Set();
// Per session, how many log items this client has read (a history replay,
// then each live event): a pending steer is matched only by an item read
// past the count at its post, never by an older steer with the same words.
const seenBySession = new Map();
let currentBranch = null;
// The bar above the composer: the folder
// name of the session's own cwd, its only project-name source since no
// route carries one. A minimal hook into this file rather than a change to composer's own
// public API alone, since neither cwd nor its basename was available to
// composer.js before this.
let currentProjectName = null;
// Which sessions keep an event stream open.
const streams = new StreamKeeper({
  open: (id, after) => openStream(id, after),
  keepBusy: api.isTauriApp,
  wantsAll: () => pluginWants(),
});

// The model/effort picker's own choice is remembered per session
// (localStorage keyed by session id, seeded from the row's last model and
// effort) and sent with every turn as model and effort. `pickerChoice` mirrors the active session's own
// localStorage entry so `sendText` reads it with no synchronous storage
// hit on every keystroke; `selectSession` reloads it (or seeds it) each
// time the active session changes.
let pickerChoice = null; // {provider, model, effort} | null

// The mode chip's own pick for the active session's
// next turn: `null` until the picker has been opened and a row chosen,
// falling back to no `mode` field on the turn at all (`sendText` below),
// the same "seeded from the row, not persisted beyond this running client"
// shape `pickerChoice` above uses for model/effort, minus the localStorage
// leg: the task names no requirement that a mode pick survive a reload, and
// the session row's own `mode` (`GET /sessions`) already reseeds the chip
// correctly on every reopen without one.
let turnMode = null; // mode string | null

// `/effort <level>`'s effort for the active session's
// next turn alone, as the terminal's `/effort` is: sent once on that turn,
// with no model or provider pinned unless the picker pinned one, then
// cleared. Never stored, so it outlives no turn and no session switch.
let turnEffort = null; // effort string | null
// Bumped on every `/effort` set, so a post clears
// only the very set it took, never the same level entered again meanwhile.
let turnEffortSet = 0;
// The picker's effort to keep once the route of a turn sent with
// `turnEffort` lands, by session, so the route's follow below never
// stores the one turn's effort as the session's. Kept in localStorage too
// (`omnix:effort-before:<id>`), so a reload that replays that route still
// keeps the picker's own; the next send taken by the server drops it, and a
// failed one puts it back.
const effortBefore = new Map(); // session id -> effort | null
// The effort each session's turn last routed at.
const runningTurns = new RunningTurns();
// The turn's planned `route`, kept
// for the picker when a raise moved the turn, and the sessions so moved.
const plannedRoute = new Map();
const raisedTurn = new Set();
// Bumped on every write of a session's kept effort, so
// a failed send puts back its earlier value only when no other send wrote
// the key meanwhile.
const effortWrites = new Map(); // session id -> count

function effortBeforeKey(sessionId) {
  return `omnix:effort-before:${sessionId}`;
}

// Whether `sessionId` has a picker effort kept from before a one turn
// `/effort`, read back from localStorage after a reload. Read again every
// time, so a second tab's pick on the same session is what this one keeps; the
// page's own copy stands only when storage cannot be read.
function effortKept(sessionId) {
  try {
    const raw = localStorage.getItem(effortBeforeKey(sessionId));
    if (raw == null) effortBefore.delete(sessionId);
    else effortBefore.set(sessionId, JSON.parse(raw).effort ?? null);
  } catch {
    // Unreadable storage: the page's own copy stands.
  }
  return effortBefore.has(sessionId);
}

function keepEffortBefore(sessionId, effort) {
  effortWrites.set(sessionId, (effortWrites.get(sessionId) ?? 0) + 1);
  effortBefore.set(sessionId, effort);
  try {
    localStorage.setItem(effortBeforeKey(sessionId), JSON.stringify({ effort }));
  } catch {
    // The page still keeps it until a reload.
  }
}

function dropEffortBefore(sessionId) {
  effortWrites.set(sessionId, (effortWrites.get(sessionId) ?? 0) + 1);
  effortBefore.delete(sessionId);
  try {
    localStorage.removeItem(effortBeforeKey(sessionId));
  } catch {
    // Nothing kept to drop.
  }
}

function pickerStorageKey(sessionId) {
  return `omnix:model-picker:${sessionId}`;
}

function loadPickerChoice(sessionId) {
  try {
    const raw = localStorage.getItem(pickerStorageKey(sessionId));
    return raw ? JSON.parse(raw) : null;
  } catch {
    return null;
  }
}

function savePickerChoice(sessionId, choice) {
  try {
    localStorage.setItem(pickerStorageKey(sessionId), JSON.stringify(choice));
  } catch {
    // A private window or a full quota loses the remembered choice for next
    // time; the picker still works for the rest of this session either way.
  }
}

// Opens the composer's model chip popover (spec section 5): fetches this
// session's own route candidates, seeds the picker from whatever choice is
// current (the picker's own remembered pick, else the session row's last
// model/effort), and commits a pick by updating the chip, the header label,
// `pickerChoice` and localStorage together, then closing the popover.
async function openModelPicker(anchor, routeInfo) {
  if (!activeSessionId) return;
  const row = sidebar.lastRows.find((r) => r.id === activeSessionId);
  const capability = row?.capability ?? "default";
  let table;
  try {
    table = await api.routes();
  } catch (err) {
    console.error("failed to load routes for the model picker", err);
    return;
  }
  const entry = table.find((r) => r.capability === capability) ?? table.find((r) => r.capability === "default");
  const candidates = entry?.candidates ?? [];
  if (candidates.length === 0) return;
  const current = pickerChoice ?? {
    provider: null,
    model: row?.model ?? candidates[0]?.model ?? null,
    effort: row?.effort ?? null,
  };
  // The presets row; a server without the route shows none.
  const presets = await api.presets().then((answer) => answer?.presets ?? [], () => []);
  const sections = pickerSections(candidates, entry?.models ?? []);
  const picker = buildModelPicker(candidates, current, (provider, model, effort) => {
    commitPick(provider, model, effort);
    popovers.close();
  }, routeInfo, entry?.models ?? [], presetRows(presets, sections, capability));
  popovers.openWith(anchor, picker, 360);
}

// The picker's commit, also `/model <id> [effort]`'s and `/preset`'s:
// the chip, `pickerChoice` and localStorage together.
function commitPick(provider, model, effort) {
  pickerChoice = { provider, model, effort };
  savePickerChoice(activeSessionId, pickerChoice);
  // A pick after a one turn `/effort` is the picker's own effort now.
  if (effortKept(activeSessionId)) keepEffortBefore(activeSessionId, effort);
  // A pick is the effort the next turn goes with,
  // so a `/effort` still pending is dropped rather than sent under it,
  // and a post still out no longer redraws the chip.
  turnEffort = null;
  turnEffortSet += 1;
  composer.setModel(model, effort, provider);
}

// The active session's route row of `GET /routes`, or null when the
// routes cannot be read.
async function sessionRoute(id) {
  const row = sidebar.lastRows.find((r) => r.id === id);
  const capability = row?.capability ?? "default";
  let table;
  try {
    table = await api.routes();
  } catch (err) {
    flash(`The routes could not be read: ${err.reason ?? err}`, { error: true });
    return null;
  }
  const entry = table.find((r) => r.capability === capability) ?? table.find((r) => r.capability === "default");
  return { capability, candidates: entry?.candidates ?? [], models: entry?.models ?? [] };
}

// `/model <id> [effort]`, the picker's pick by name, held for the
// session as every pick is; a name or effort it does not know says so.
async function setModelArgs(args) {
  const id = activeSessionId;
  if (!id) {
    flash(noSessionLine("model"));
    return;
  }
  const route = await sessionRoute(id);
  if (!route || id !== activeSessionId) return;
  const pick = modelArgs(args, route.candidates, route.models);
  if (pick.error) {
    flash(pick.error, { error: true });
    return;
  }
  commitPick(pick.provider, pick.model, pick.effort);
  flash(`Model ${pick.model}${pick.effort ? ` at effort ${pick.effort}` : ""} for this session`);
}

// `/preset <name>`, one of the picker's presets rows by name.
async function pickPreset(name) {
  const id = activeSessionId;
  if (!id) return;
  const route = await sessionRoute(id);
  let presets = [];
  try {
    presets = (await api.presets())?.presets ?? [];
  } catch (err) {
    flash(`The presets could not be read: ${err.reason ?? err}`, { error: true });
    return;
  }
  if (!route || id !== activeSessionId) return;
  const rows = presetRows(presets, pickerSections(route.candidates, route.models), route.capability);
  const preset = rows.find((r) => r.name === name);
  if (!preset) {
    flash(`Unknown preset ${name}; this session can pick: ${rows.map((r) => r.name).join(", ")}`, { error: true });
    return;
  }
  commitPick(preset.provider, preset.model, preset.effort);
  flash(`Preset ${name}: ${preset.model}${preset.effort ? ` ${preset.effort}` : ""} for this session`);
}

// `/permissions <mode>`, the server's own words for `/mode`'s
// pick; an unknown one lists them and sets nothing.
function setPermissions(word) {
  const mode = permissionsMode(word);
  if (!mode) {
    flash(`/permissions <mode>: ${PERMISSION_MODES.slice(0, -1).join(", ")} or ${PERMISSION_MODES.at(-1)}`);
    return;
  }
  if (!activeSessionId) {
    flash(noSessionLine("permissions"));
    return;
  }
  turnMode = mode;
  composer.setMode(turnMode);
  flash(`Mode ${mode} from the next turn`);
}

// The efforts of the candidate the next turn goes to: the picker's pick,
// else the route's first candidate; what `ultrathink` reads.
// The candidate the running turn's last `route` named, with its efforts;
// null when the routes cannot be read or list it.
async function runningCandidate(id) {
  const running = runningTurns.get(id);
  const route = await sessionRoute(id);
  if (!route) return null;
  const rows = pickerSections(route.candidates, route.models).flatMap((s) => s.rows);
  return rows.find((r) => r.provider === running?.provider && r.model === running?.model) ?? { efforts: [], model: running?.model };
}

async function nextCandidate(id, choice) {
  const route = await sessionRoute(id);
  if (!route) return null;
  const rows = pickerSections(route.candidates, route.models).flatMap((s) => s.rows);
  return (choice?.model ? rows.find((r) => isCurrentPick(r, choice)) : null) ?? rows[0] ?? null;
}

// `/effort <level>` sets the effort for the active session's
// next turn alone (`turnEffort`, never the picker's
// stored choice, so no model or provider is pinned), checked against the
// efforts the picker's model takes, else the route's first candidate's
// (`GET /routes`), in the terminal's words; no level says what is set.
async function setEffort(level) {
  if (!activeSessionId) return;
  const sid = activeSessionId;
  const row = sidebar.lastRows.find((r) => r.id === sid);
  let table;
  try {
    table = await api.routes();
  } catch (err) {
    flash(`The routes could not be read: ${err.reason ?? err}`, { error: true });
    return;
  }
  const capability = row?.capability ?? "default";
  const entry = table.find((r) => r.capability === capability) ?? table.find((r) => r.capability === "default");
  const candidates = entry?.candidates ?? [];
  // The picker's model when one is pinned, else the route's first
  // candidate, as the terminal checks it.
  const wanted = pickerChoice?.model ?? null;
  const candidate = candidates.find((c) => c.model === wanted && (!pickerChoice?.provider || c.provider === pickerChoice.provider))
    ?? candidates[0];
  if (!candidate) {
    flash("This session has no route to set an effort on", { error: true });
    return;
  }
  const efforts = Array.isArray(candidate.efforts) ? candidate.efforts : [];
  if (!level) {
    const current = turnEffort;
    flash(current ? `Effort ${current} for the next turn` : "/effort <level> sets the next turn's effort");
    return;
  }
  if (efforts.length === 0) {
    flash(`${candidate.model} takes no effort setting`, { error: true });
    return;
  }
  if (!efforts.includes(level)) {
    flash(`Unknown effort ${level}; ${candidate.model} takes: ${efforts.join(", ")}`, { error: true });
    return;
  }
  if (sid !== activeSessionId) return;
  turnEffort = level;
  turnEffortSet += 1;
  composer.setModel(composer.model.name, level, composer.model.provider);
  flash(`Effort ${level} for the next turn`);
}

// `/mode <word>`, the terminal's words for the next
// turn's mode (`tui/app.rs`'s `MODES`), set as the mode chip's picker sets
// it; no word, or one it does not know, says the words.
const MODE_WORDS = {
  ask: "default",
  auto: "auto",
  edits: "acceptEdits",
  plan: "plan",
  bypass: "bypassPermissions",
};

function setTurnMode(word) {
  const key = Object.keys(MODE_WORDS).find((k) => k === word || MODE_WORDS[k] === word);
  if (!activeSessionId || !key) {
    flash("/mode <mode>: ask, auto, edits, plan or bypass");
    return;
  }
  turnMode = MODE_WORDS[key];
  composer.setMode(turnMode);
  flash(`Mode: ${key} (${turnMode}) from the next turn`);
}

// `/fork <n>` and `/rewind [n]`'s one home: a fork of
// the active session before your nth last message, its text and files back
// in the composer, as Fork from here does. the
// session is the one it was typed in, and once another is opened while
// its log is read, nothing is forked.
async function forkBefore(command, n) {
  if (!Number.isInteger(n) || n < 1) {
    flash(`/${command} <n>: n counts your messages back from the last, 1 or more`);
    return;
  }
  const id = activeSessionId;
  const items = await sessionItems(id);
  if (!items || id !== activeSessionId) return;
  const users = items.filter((i) => i.item === "user");
  const message = users[users.length - n];
  if (!message) {
    flash(`There is no message ${n} back`);
    return;
  }
  await forkSession(id, {
    ordinal: users.length - n,
    text: message.data?.text ?? "",
    attachments: message.data?.attachments ?? [],
  });
}

// The session's log for a slash command, or null with the reason flashed
// when it cannot be read.
async function sessionItems(id) {
  try {
    return await api.session(id);
  } catch (err) {
    flash(`The session could not be read: ${reasonOf(err)}`, { error: true });
    return null;
  }
}

// `/copy [n]`, the terminal's: the text of this
// session's nth last reply (1 by default), read from its log, on the
// clipboard.
async function copyReply(args) {
  if (!activeSessionId) return;
  const n = args ? Number(args) : 1;
  if (!Number.isInteger(n) || n < 1) {
    flash("/copy <n>: n counts the replies back from the last, 1 or more");
    return;
  }
  const items = await sessionItems(activeSessionId);
  if (!items) return;
  const replies = items
    .filter((i) => i.item === "assistant")
    .map((i) => (Array.isArray(i.data?.content) ? i.data.content : [])
      .filter((b) => b?.type === "text" && typeof b.text === "string")
      .map((b) => b.text)
      .join(""))
    .filter((text) => text.trim());
  const text = replies[replies.length - n];
  if (text == null) {
    flash(n === 1 ? "No reply to copy yet" : `There is no reply ${n} back`);
    return;
  }
  try {
    await navigator.clipboard.writeText(text);
    flash(n === 1 ? "Copied the last reply" : `Copied the reply ${n} back`);
  } catch (err) {
    flash(`Could not copy: ${reasonOf(err)}`, { error: true });
  }
}

// The notification switches `/notify` sets together, Settings >
// Notifications' four.
const NOTIFY_KEYS = ["park", "turn_end", "child_done", "routine"];

// `/notify on` or `/notify off` sets every notification
// switch at once (the desktop's form of the terminal's one `notify`);
// anything else says how they stand.
async function setNotify(arg) {
  let saved;
  try {
    saved = await api.desktopSettings();
  } catch (err) {
    flash(`The notification settings could not be read: ${err.reason ?? err}`, { error: true });
    return;
  }
  const now = saved?.notifications ?? {};
  if (arg !== "on" && arg !== "off") {
    const on = NOTIFY_KEYS.filter((k) => now[k]).length;
    const state = on === NOTIFY_KEYS.length ? "on" : on === 0 ? "off" : `on for ${on} of ${NOTIFY_KEYS.length}`;
    flash(`Notifications ${state}; /notify on or /notify off`);
    return;
  }
  const notifications = { ...now };
  for (const k of NOTIFY_KEYS) notifications[k] = arg === "on";
  try {
    await api.setDesktopSettings({ notifications });
  } catch (err) {
    flash(`Notifications could not be turned ${arg}: ${err.reason ?? err}`, { error: true });
    return;
  }
  flash(`Notifications ${arg}`);
}

// Opens the composer's mode chip popover, the model
// picker's own `openModelPicker` shape; no fetch needed first, since the
// mode list is fixed rather than a server-supplied candidate table.
function openModePicker(anchor, currentMode) {
  const picker = buildModePicker(
    currentMode,
    (mode) => {
      turnMode = mode;
      composer.setMode(mode);
      popovers.close();
    },
    composer.routeProvider,
  );
  popovers.openWith(anchor, picker, 220);
}

function toggleSidebar() {
  const collapsed = els.shell.classList.toggle("sidebar-collapsed");
  const btn = els.header.querySelector('[aria-label="Toggle the sidebar"]');
  if (btn) btn.classList.toggle("active", collapsed);
}

function openSettings(section = null) {
  popovers.close();
  settings.open(section);
}

// The app's keys, Cmd in place of Ctrl on macOS
// (`isModKey`), each also a title bar row that shows it: Ctrl+, Settings,
// Ctrl+N a new session in the current folder, Ctrl+W back to the empty
// state (the session stays), Ctrl+Shift+W closes the right column. A
// focused terminal keeps its keys (Ctrl+W erases a word in a shell), a
// field keeps Ctrl+W, so does Settings while it covers the window, and a
// held Ctrl+N starts one session, not one per repeat.
document.addEventListener("keydown", (e) => {
  if (!isModKey(e) || e.altKey || e.defaultPrevented) return;
  // A link's card owns the keyboard, as Settings does.
  if (isLinkCardOpen() && ["Comma", "KeyN", "KeyW"].includes(e.code)) {
    e.preventDefault();
    return;
  }
  const focus = document.activeElement;
  if (focus?.closest(".term-screen")) return;
  const inField = !!focus?.closest("input, textarea, select, [contenteditable]:not([contenteditable='false'])");
  const closeView = !inField && !settings.isOpen && (() => closeSessionView());
  const run = {
    "Comma": !e.shiftKey && (() => openSettings()),
    "KeyN": !e.shiftKey && !e.repeat && (() => newSessionHere()),
    "KeyW": e.shiftKey ? () => rightcol.close() : closeView,
  }[e.code];
  if (e.code === "KeyN" && e.repeat) e.preventDefault();
  if (!run) return;
  e.preventDefault();
  run();
});

// File > New session and Ctrl+N: the session on screen's folder, else the
// folder picker.
function newSessionHere() {
  return createSession(activeSessionId ? sessionCwd(activeSessionId) : null).catch((err) =>
    flash(`Could not start a session: ${reasonOf(err)}`, { error: true }),
  );
}

// File > Close session and Ctrl+W: the window shows no session, its row
// stays in the sidebar and its draft waits for its return.
function closeSessionView() {
  const id = activeSessionId;
  if (!id) return;
  drafts.set(id, composer.takeDraft());
  showNoSession();
  streams.active = null;
  streams.release(id);
}

// A `.term-screen` (the pty's own VT surface) draws no
// `<input>`, so it takes keyboard focus itself (`tabIndex`) and this is the
// one place that watches for it, forwarding every key the focused tab does
// not itself need for a browser affordance (Tab moving focus, Backspace
// navigating back) straight to the pty as bytes.
document.addEventListener("keydown", (e) => {
  if (!document.activeElement?.closest(".term-screen")) return;
  if (rightcol.handleTerminalKeyDown(e)) e.preventDefault();
});
document.addEventListener("paste", (e) => {
  if (!document.activeElement?.closest(".term-screen")) return;
  if (rightcol.handleTerminalPaste(e)) e.preventDefault();
});

// The one Escape handler for the overlays of `popovers.js`, `settings.js`,
// `diff-pane.js` and `rightcol.js`, so a press closes only the topmost, in
// the order the Claude Code and Codex desktop apps stack them: a popover
// sits above settings,
// which sits above the review pane, which sits above the column itself.
document.addEventListener("keydown", (e) => {
  if (e.key !== "Escape") return;
  if (titlebar.closeIfOpen()) {
    e.preventDefault();
  } else if (header.closeIfOpen()) {
    e.preventDefault();
  } else if (sidebar.closeIfOpen()) {
    e.preventDefault();
  } else if (popovers.isOpen) {
    e.preventDefault();
    popovers.close();
  } else if (settings.isOpen) {
    e.preventDefault();
    settings.close();
  } else if (notices.dismissNewest()) {
    e.preventDefault();
  } else if (rightcol.diffPane.isOpen) {
    e.preventDefault();
    rightcol.diffPane.close();
  } else if (rightcol.isOpen) {
    e.preventDefault();
    rightcol.close();
  }
});

document.addEventListener("omnix:select-session", (e) => {
  const id = e.detail?.id;
  if (id) selectSession(id);
});

// A toast's click never reaches the app on Windows, so each
// toast `events.rs` raises also lands here as `omnix://notified`
// `{session, title, body}`, a notice whose "Jump to it" opens the session
// (`notices.js`); `omnix:notified` is the same thing as a page event.
const notices = new NoticesList((id) => {
  if (sidebar.hasRow(id)) selectSession(id);
  else flash("That session was deleted");
});
function addNotice(notice) {
  if (notice?.session === activeSessionId && document.hasFocus()) return;
  notices.add(notice ?? {});
}
document.addEventListener("omnix:notified", (e) => addNotice(e.detail));
// The mods' panes, band, statuses and toasts (`mods.js`).
installMods({
  rightcol: els.rightcol,
  composer: els.composer,
  transcript: els.transcript,
  notices,
  session: () => activeSessionId,
  openColumn: () => rightcol.open(),
  onLog: (text) => flash(text),
  // Held while a reply streams, landing after its last part.
  logRow: (text) => transcript.pushRowAfterReply(text),
  panel,
  openLink: openExternalLink,
  markdown: (text) => {
    const out = document.createDocumentFragment();
    for (const block of parseMarkdownBlocks(text)) out.appendChild(renderMarkdownBlock(block));
    return out;
  },
});
window.__TAURI__?.event?.listen("omnix://notified", (e) => addNotice(e.payload));

// An `omnix://` link, as `deeplink.rs` parsed it (the one the
// app started with, taken at boot, or a second launch's, `omnix://deep-link`;
// `omnix:deep-link` is the same as a page event). Only open and session
// exist; the parser refuses anything else and the page says why.
function followLink(action) {
  if (action?.kind === "session") {
    if (sidebar.hasRow(action.id)) selectSession(action.id);
    else flash(`No session ${action.id}`, { error: true });
  } else if (action?.kind === "open") {
    // The folder exists (`deeplink.rs` refuses one that does not); nothing
    // runs in it, not git nor launch.json, until the person says Open.
    confirmOpenFolder(action.folder, () =>
      createSession(action.folder).catch((err) => flash(`Could not open ${action.folder}: ${reasonOf(err)}`, { error: true })),
      action.source,
    );
  } else if (action?.kind === "refused") {
    flash(`Refused ${action.link}: ${action.reason}`, { error: true });
  }
}
document.addEventListener("omnix:deep-link", (e) => followLink(e.detail));
window.__TAURI__?.event?.listen("omnix://deep-link", (e) => followLink(e.payload));

// Bumped by every `selectSession`, so one a later call overtook while it
// awaited stops there instead of replaying into the newer transcript.
let selectGen = 0;

// The highest `seq` drawn per session, so no
// item is drawn twice, and the live events that arrive while a session
// opens, held until its replay is drawn (`{count, events}`, one count per
// open in flight).
const drawnSeq = new Map();
const opening = new Map();

async function selectSession(id) {
  const entry = opening.get(id) ?? { count: 0, events: [] };
  entry.count += 1;
  opening.set(id, entry);
  try {
    return await openSession(id);
  } finally {
    entry.count -= 1;
    if (entry.count === 0) {
      opening.delete(id);
      // Only what the replay did not already draw, in arrival order; a
      // turn that ended during the open still hands back.
      api.releaseHeld(
        entry.events,
        drawnSeq.get(id) ?? 0,
        (event) => handleEvent(id, event),
        (event) => turnEnded(id, event),
      );
    }
  }
}

async function openSession(id) {
  const gen = ++selectGen;
  // The composer's draft is the session's own. The one left keeps
  // its draft for its return (a deleted one's goes with it), and this one
  // gets its own back, or an empty composer. With no session open yet the
  // draft stays, so text typed before the first session is not lost, and
  // this one's own draft (its row left a snapshot while on screen) goes
  // ahead of it.
  const kept = activeSessionId ? null : drafts.get(id);
  if (activeSessionId && activeSessionId !== id) {
    const left = composer.takeDraft();
    if (sidebar.hasRow(activeSessionId)) drafts.set(activeSessionId, left);
    composer.putDraft(drafts.get(id));
    drafts.delete(id);
  }
  activeSessionId = id;
  modsSessionChanged();
  notices.drop(id);
  noteHistory(id);
  emitPluginItem("active-session", activeForPlugins(), id);
  if (kept) {
    drafts.delete(id);
    restoreDraft(id, [kept]);
  }
  sidebar.select(id);
  // The log is asked first and read while the
  // header (git) and the launch servers fill in as they answer.
  const logRead = api.readLog(id);
  logRead.catch(() => {});
  els.transcript.innerHTML = "";
  mountChatSlots(els.transcript);
  transcript.resetSession(id);
  drawnSeq.set(id, 0);
  const row = sidebar.lastRows.find((r) => r.id === id);
  // Every path a row or card shows from here
  // on reads relative to this session's own cwd.
  transcript.setCwd(sessionCwd(id));
  approval.hide();
  status.reset();
  composer.setCacheHit(null);
  rightcol.diffPane.close();
  // The goal bar and loops strip are this
  // session's, never the last one's.
  goalBar.update(row ?? { id });
  // Switching onto a running top level
  // session must drop it from the Background tasks list and the composer
  // chip right away, not only on the next firehose row; switching away from
  // one must bring it back the same way.
  rightcol.setSessions(sidebar.lastRows, activeSessionId);
  // The terminal pane follows the active session (its
  // own tab set, kept alive in the background across a switch) and a
  // freshly opened tab's pty starts in this session's own cwd.
  rightcol.setActiveSessionForTerminal(id, sessionCwd(id));
  // The project chip and the branch pill both need this session's
  // real cwd, which `cwdBySession` alone only has for a session this browser
  // session itself created; `sessionCwd` (already defined below for the
  // approval card's own relative paths) falls back to the server's own row,
  // so a session that existed before this client opened still gets both.
  // The branch reaches the diff bar through `onBranch` when git answers.
  header.show(row, sessionCwd(id));
  currentBranch = header.branch;
  const cwd = cwdBySession.get(id) ?? row?.cwd ?? null;
  currentProjectName = cwd ? cwd.replace(/[\\/]+$/, "").split(/[\\/]/).pop() : null;
  composer.setDiffBar(null, null);
  // The composer's Ask/Auto label reads the
  // session row's real resolved mode, which `GET /sessions` carries.
  // `resetMode`, not `setPermissionMode`, on an actual
  // session switch: it also drops whatever mode was picked for the
  // session just left behind, seeding the chip from this one's own row.
  composer.resetMode(row?.mode ?? null);
  turnMode = null;
  turnEffort = null;
  composer.setRunning(!!row?.running, !!row?.awaiting);
  composer.setRateLimits(row?.rate_limits);
  composer.setWaiting(row?.waiting_until ?? null);
  // The picker's own remembered choice for this
  // session, seeded from the row's last `model`/`effort` the first time
  // there is nothing remembered.
  const seedEffort = effortKept(id) ? effortBefore.get(id) : row?.effort ?? null;
  pickerChoice =
    loadPickerChoice(id) ?? (row?.model ? { provider: row.provider ?? null, model: row.model, effort: seedEffort } : null);
  // A `/effort` set and not sent is dropped on a
  // switch (`turnEffort` above), so the chip reads this one's picker effort (a
  // replayed `route` below draws it again for a session that ran a turn).
  composer.setModel(pickerChoice?.model ?? row?.model ?? "no route yet", pickerChoice?.effort ?? null, pickerChoice?.provider ?? null);
  rightcol.setServersForCwd(cwdBySession.get(id) ?? row?.cwd ?? null).catch((err) => {
    console.error("launch_config failed", err);
  });

  // The history through the paged log, 500 items a read,
  // then the stream from after the last `seq` read, so a long log is read
  // in pages and never sent twice. An item's `seq` is its place in
  // `GET /sessions/{id}`'s array, the header being 0. The replay draws
  // into a fragment that joins the page once, then scrolls once.
  let lastSeq = 0;
  try {
    const items = await logRead;
    if (gen !== selectGen) return;
    transcript.beginReplay();
    try {
      for (const item of items) {
        settleSteer(id, item.item, item.data ?? {}, item.seq);
        applyToViews(id, item.item, item.data ?? {}, item.seq);
        lastSeq = item.seq;
      }
    } finally {
      transcript.endReplay();
    }
    seenBySession.set(id, lastSeq + 1);
  } catch (err) {
    if (gen !== selectGen) return;
    console.error("failed to load session history", err);
  }
  // A log a killed server left ending mid turn replays as busy; the row
  // says whether a turn really runs, so Undo is not held back forever.
  transcript.undoCards.setBusy(busyReason(row));
  keepSteersLast(id);
  renderQueue();
  noteRead();
  // A `!` line this session still runs keeps its running card
  // and the composer's hint; another session's line shows neither.
  const shellHere = shellLines.running?.sessionId === id ? shellLines.running : null;
  composer.setShellRunning(shellHere);
  if (shellHere) transcript.showShellRunning(shellHere.command);

  // A stream open per session ever opened ran, in dev mode, into the
  // browser's six connections per origin after a few forks, and every
  // later fetch hung; in the app it kept a Rust
  // thread and an SSE connection per session forever. `streams` decides
  // which stay open (`ui/js/streams.js`); the firehose keeps every row
  // either way.
  streams.show(id, lastSeq);
}

function openStream(id, after) {
  const stop = new AbortController();
  api.openEvents(id, (event) => {
    // Live items only, and a background session's only when a
    // plugin takes that kind.
    if (id === activeSessionId || pluginWants(event.type)) emitPluginItem(event.type, event.data, id);
    handleEvent(id, event);
  }, stop.signal, after).catch((err) => {
    console.error("event stream ended", err);
    // A start that failed holds no stream: the next show opens again.
    streams.failed(id, stop);
  });
  return stop;
}

// The session's own cwd, wherever it is known from (a session created this
// browser session first, else the server's own row, `GET /sessions`, for a session
// that existed before this client opened).
function sessionCwd(sessionId) {
  return cwdBySession.get(sessionId) ?? sidebar.lastRows.find((r) => r.id === sessionId)?.cwd ?? null;
}

function handleEvent(sessionId, event) {
  const held = opening.get(sessionId);
  if (held) {
    held.events.push(event);
    return;
  }
  const at = event.seq ?? seenBySession.get(sessionId) ?? 0;
  seenBySession.set(sessionId, at + 1);
  streams.note(sessionId, event.seq);
  settleSteer(sessionId, event.type, event.data ?? {}, at);
  if (sessionId === activeSessionId) {
    applyToViews(sessionId, event.type, event.data, event.seq);
  }
  if (event.type === "turn.done") {
    turnEnded(sessionId, event);
    streams.turnDone(sessionId);
  }
  // The sidebar row, the right column's task list and (for the active
  // session) the header title all follow the server wide firehose
  // (`onSessionsChanged` below), not a `GET /sessions` refresh triggered off
  // this session's own events; nothing here fetches.
}

// Live only, never on a replay of history: a turn a Stop ended hands back
// what was lined up for it, whatever reason it ended with (a turn that
// ended on its own just as Stop was pressed drops its steers too); one
// that ended on its own lets the queue go on once the row reads idle
// (`onSessionChanged`). A `turn.done` that arrived while the session
// opened runs this too, though the replay drew it (`api.releaseHeld`).
function turnEnded(sessionId, event) {
  if (stopping.delete(sessionId) || event.data?.stop?.reason === "aborted") handBack(sessionId);
}

function applyToViews(sessionId, type, data, seq = null) {
  if (seq != null) {
    if (seq <= (drawnSeq.get(sessionId) ?? 0)) return;
    drawnSeq.set(sessionId, seq);
  }
  // The line an item drew carries its `seq`, so a search
  // hit can scroll to it.
  const before = transcript.lastLine();
  transcript.apply(type, data);
  tagSeq(transcript.lastLine(), before, seq);
  if (type === "usage" && data?.kind !== "handoff" && sessionId === activeSessionId) {
    composer.setCacheHit(cacheHit(data));
  }
  if (sessionId === activeSessionId && !transcript.replayFragment) noteRead();
  status.apply(type, data);
  keepSteersLast(sessionId);
  if (type === "route") {
    // What the running turn runs at, which an
    // `ultrathink` steer compares against (a raising steer logs one too).
    runningTurns.route(sessionId, data);
    if (data.planned) {
      plannedRoute.set(sessionId, data);
      raisedTurn.delete(sessionId);
    }
    if (data.raised) raisedTurn.add(sessionId);
    // A raise is no pick: the picker keeps the session's own choice (the
    // chip shows what runs), and the final route of a raised turn is read as
    // its planned one, provider, model and effort together.
    const pick = routePick(data, {
      planned: plannedRoute.get(sessionId) ?? null,
      raisedTurn: raisedTurn.has(sessionId),
    });
    if (data.raised && sessionId === activeSessionId && !transcript.replayFragment) {
      flash(ultrathinkRaisedLine(data.effort));
    }
    if (sessionId === activeSessionId && data.raised) {
      // The chip shows the raised level while the turn runs; the picker
      // (the next turn's choice) is left alone.
      const chip = routeChip(data, pick);
      composer.setModel(chip.model ?? "no route yet", turnEffort ?? chip.effort, chip.provider, data.skipped);
    } else if (sessionId === activeSessionId && pick) {
      // After a turn `/effort` set alone, the chip
      // reads the effort the next turn goes with, the picker's own.
      const effort = effortKept(sessionId) ? effortBefore.get(sessionId) : pick.effort;
      // Sweep closing set: a `/effort` still pending stays on the chip.
      composer.setModel(pick.model, turnEffort ?? effort, pick.provider, data.skipped);
      // The route a turn actually ran on is the truth the picker's own
      // remembered choice follows (a client restores its picker on reopen
      // from this same field, docs/omnix.md 4.10), so a turn sent with no
      // `model` (the very first one) still leaves the picker pointed at
      // whatever the router picked, not stuck on "no route yet".
      pickerChoice = { provider: pick.provider, model: pick.model, effort };
      savePickerChoice(sessionId, pickerChoice);
    }
  }
  if (type === "turn.done") {
    runningTurns.done(sessionId);
    raisedTurn.delete(sessionId);
  }
  if (type === "approval.needed") {
    const turn = lastTurnBySession.get(sessionId) ?? "";
    // The card's own diff title reads
    // relative to this session's cwd.
    approval.show(sessionId, turn, data, sessionCwd(sessionId));
  }
  // A fork's marker settles an approval its copy ended on. A hook's own
  // line (`error` with `hook: true`, a Notification hook's message as the
  // card appears) settles nothing.
  // Nor does a refused settings file or a background notice: only a failed turn settles.
  const settles = type === "error" ? errorShape(data) === "error" : true;
  if (settles && ["tool.result", "decision", "turn.done", "error", "fork"].includes(type)) {
    const current = approval.current;
    const settled = type !== "tool.result" || data.id === current?.toolCallId;
    if (current && current.sessionId === sessionId && settled) approval.hide();
  }
  // Stop control: flips back to Send the moment this turn ends, rather than
  // waiting on the next `session.changed` row.
  // A steer still unlogged means the server runs it as the next turn, so
  // the session stays running.
  if (type === "turn.done" && sessionId === activeSessionId && !pendingSteers.get(sessionId)?.length) {
    composer.setRunning(false);
  }
  // A turn may have switched the branch: live only.
  if (type === "turn.done" && sessionId === activeSessionId && !transcript.replayFragment) header.refreshGit();
}

// The `GET /events` firehose's own `session.changed` row: updates the sidebar
// and the right column's Background tasks panel for every session, not only
// the one on screen, and refreshes the header title when the row belongs to
// the active session, since the server's own first-user-item title (docs/omnix.md 4.10)
// can change after the header was first shown.
function onSessionChanged(row) {
  // A row sent just before its delete landed must not bring it back.
  if (droppedIds.has(row.id)) return;
  sidebar.upsertRow(row);
  recordUsageSoon();
  streams.row(row);
  rightcol.setSessions(sidebar.lastRows, activeSessionId);
  paintStartUsage();
  // A compare card's Apply follows its run.
  if (row.best_of || row.worktree) refreshCompareCards();
  if (row.id === activeSessionId) showActiveRow(row);
  // Idle with a steer still unlogged, or after a Stop whose `turn.done`
  // this client never saw: the server dropped what was lined up, so it
  // goes back to the composer rather than waiting forever.
  if (!row.running && !row.awaiting) {
    // The turn this client posted is over: a steer into one another
    // client (the TUI) starts next goes without `expected_turn` rather
    // than with this stale id, which would answer 409 and only queue it.
    lastTurnBySession.delete(row.id);
    if (stopping.delete(row.id) || pendingSteers.get(row.id)?.length) handBack(row.id);
    else flushQueue(row.id);
  }
}

// ---- steering and the queue --------------------------------

// Enter while a turn runs: the text goes to the running turn at its next
// step boundary, drawn meanwhile as a user card marked "Steering" at the
// foot of the transcript; the logged `user` item replaces it
// (`applyToViews`). A 409 (the turn just ended, or another one is running)
// queues the text instead, so nothing typed is lost.
async function steerText(id, text) {
  if (!id) return;
  // The word raises the rest of the running turn,
  // never lowering it; the steer carries the level.
  let effort;
  let asked = null;
  if (mentionsUltrathink(text)) {
    // The turn's own route item says what it runs at; before it arrives
    // the steer carries no effort.
    const running = runningTurns.get(id);
    const known = running !== null;
    const candidate = known ? await runningCandidate(id) : null;
    const current = running?.effort ?? null;
    const provider = running?.provider ?? null;
    effort = known ? steerEffort(text, { efforts: candidate?.efforts ?? [], current }) ?? undefined : undefined;
    const line = ultrathinkSteerLine(text, {
      efforts: candidate?.efforts ?? [],
      raised: effort ?? null,
      current,
      model: running?.model ?? null,
      loaded: candidate !== null || !known,
      provider,
      known,
    });
    // An API turn's raise is only asked for until the loop logs it; the
    // other lines claim nothing and show at once.
    if (effort && !CLI_PROVIDERS.includes(provider)) asked = line;
    else flash(line);
  }
  const el = document.createElement("div");
  el.className = "line user-turn is-steering";
  const mark = document.createElement("span");
  mark.className = "steering-mark";
  mark.textContent = "Steering";
  const body = document.createElement("div");
  body.className = "user-turn-text";
  body.textContent = text;
  el.append(mark, body);
  const pending = pendingSteers.get(id) ?? [];
  const entry = { text, el, after: seenBySession.get(id) ?? 0 };
  pending.push(entry);
  pendingSteers.set(id, pending);
  if (id === activeSessionId) {
    transcriptAppend(els.transcript, el);
    el.scrollIntoView({ block: "end" });
  }
  try {
    await api.steer(id, text, lastTurnBySession.get(id), effort);
    // The server took it (a 202 means asked): the running effort moves
    // only when the loop's own `raised` route item arrives.
    if (asked) flash(asked);
  } catch (err) {
    // Already handed back (the row read idle first): nothing more to do.
    const at = pending.indexOf(entry);
    if (at < 0) return;
    pending.splice(at, 1);
    el.remove();
    if (!/\b409\b/.test(String(err)) && id === activeSessionId) {
      transcript.apply("error", { message: String(err) });
    }
    queueMessage(id, { text, attachments: [] });
    const row = sidebar.lastRows.find((r) => r.id === id);
    if (row && !row.running && !row.awaiting) flushQueue(id);
  }
}

// A logged steer, the `at`th item this client read of `sessionId`'s log,
// replaces the oldest pending card with its words posted before it.
function settleSteer(sessionId, type, data, at) {
  if (type !== "user" || data.steer !== true) return;
  const pending = pendingSteers.get(sessionId) ?? [];
  const i = pending.findIndex((s) => s.text === data.text && at >= s.after);
  if (i >= 0) pending.splice(i, 1)[0].el.remove();
}

// Unlogged steer cards stay below whatever the turn draws meanwhile.
function keepSteersLast(sessionId) {
  if (sessionId !== activeSessionId) return;
  for (const s of pendingSteers.get(sessionId) ?? []) {
    if (lastTranscriptLine(els.transcript) !== s.el) transcriptAppend(els.transcript, s.el);
  }
}

function queueMessage(id, item) {
  if (!id) return;
  const queue = queuedBySession.get(id) ?? [];
  queue.push(item);
  queuedBySession.set(id, queue);
  renderQueue();
}

function renderQueue() {
  const queue = (activeSessionId && queuedBySession.get(activeSessionId)) || [];
  composer.setQueue(queue, (i) => {
    queue.splice(i, 1);
    renderQueue();
  });
}

// Sends the oldest queued message once the session is idle and its turn
// ended on its own. Its chip stays until the server took it: a 409 (a turn
// started meanwhile) leaves it at the head for the next idle row, and a
// refusal (said as for any send) puts it back in the composer.
const flushing = new Set();
async function flushQueue(id) {
  const queue = queuedBySession.get(id);
  if (!queue?.length || flushing.has(id) || stopping.has(id) || pendingSteers.get(id)?.length) return;
  flushing.add(id);
  const item = queue[0];
  const outcome = await sendText(item.text, item.attachments, id, true);
  flushing.delete(id);
  if (outcome === "busy") return;
  const at = queue.indexOf(item);
  if (at >= 0) queue.splice(at, 1);
  renderQueue();
  if (!outcome) restoreDraft(id, [item]);
}

// A stopped turn's queue and the steers it never took go back into that
// session's composer, the way Codex restores its queue on an interrupt.
function handBack(id) {
  const steers = pendingSteers.get(id) ?? [];
  for (const s of steers) s.el.remove();
  pendingSteers.delete(id);
  const items = [...steers.map((s) => ({ text: s.text, attachments: [] })), ...(queuedBySession.get(id) ?? [])];
  queuedBySession.delete(id);
  renderQueue();
  restoreDraft(id, items);
}

// `items` back in `id`'s composer draft, ahead of anything typed since.
function restoreDraft(id, items) {
  if (items.length === 0) return;
  const current = id === activeSessionId ? composer.takeDraft() : drafts.get(id);
  const draft = {
    text: [...items.map((i) => i.text), current?.text ?? ""].filter(Boolean).join("\n"),
    attachments: [...items.flatMap((i) => i.attachments), ...(current?.attachments ?? [])],
    refusals: current?.refusals ?? [],
  };
  if (id === activeSessionId) composer.putDraft(draft);
  else drafts.set(id, draft);
}

// The new title shows in the sidebar row at once, then the
// stored one (trimmed by the server) replaces it; the header redraws from
// the firehose's own `session.changed` row, as for any other title change.
// A refusal puts the previous title back and rethrows, so the rename box can say
// why.
async function renameSession(id, title) {
  const before = sidebar.lastRows.find((r) => r.id === id)?.title ?? null;
  sidebar.setTitle(id, title);
  let renamed;
  try {
    renamed = await api.renameSession(id, title);
  } catch (err) {
    sidebar.setTitle(id, before);
    throw err;
  }
  sidebar.setTitle(id, renamed.title);
  rightcol.setSessions(sidebar.lastRows, activeSessionId);
}

// Forks `id` and opens the fork selected. `from` (a user
// message's "Fork from here": `{ordinal, text, attachments}`, the
// transcript's count of that user item) forks just before that message and
// puts its text and files back in the fork's composer to edit and send
// again, as Codex's backtrack and Claude Code's /rewind branch at a
// message; `null` forks the whole log. The server refuses a cut into a
// running turn (409), and a refusal is said in an error flash. A log from
// before the `session` item has its first message right after the header,
// so forking before it is a cut at the header (`at_item` 0), which the
// server takes as a fork that keeps nothing but its marker.
async function forkSession(id, from) {
  try {
    let atItem = null;
    if (from != null) {
      const items = await api.session(id);
      const users = items.flatMap((item, n) => (item.item === "user" ? [n] : []));
      if (users[from.ordinal] == null) throw new Error("that message is no longer in the log");
      atItem = users[from.ordinal] - 1;
    }
    const cwd = sessionCwd(id);
    const fork = await api.forkSession(id, atItem);
    if (cwd) cwdBySession.set(fork.id, cwd);
    // A fork's copied `route` of a turn `/effort` set
    // alone keeps the source's own effort, on its picker and its chip.
    if (effortKept(id)) keepEffortBefore(fork.id, effortBefore.get(id));
    await selectSession(fork.id);
    if (from != null) await refillComposer(id, fork.id, from);
  } catch (err) {
    flash(`Could not fork: ${reasonOf(err)}`, { error: true });
  }
}

// The forked-away message back in the fork's composer, which opened empty
// (the draft left on the source stays with the source): its text, and each
// of its files read back from the source's store. The Tauri app's URL is
// already a base64 data URL; dev mode's is a blob URL. Stops if the user
// leaves the fork before the files are read. The reads queue as the
// composer's own reading, so a send pressed before they finish waits for
// the files instead of going without them.
async function refillComposer(sourceId, forkId, { text, attachments }) {
  // The user may have opened another session while the fork was opening.
  if (activeSessionId !== forkId) return;
  composer.input.value = text ?? "";
  composer.input.focus();
  await composer.queueReading(() => refillFiles(sourceId, forkId, attachments));
}

async function refillFiles(sourceId, forkId, attachments) {
  for (const a of attachments ?? []) {
    try {
      const url = await api.attachmentUrl(sourceId, String(a.path).split(/[\\/]/).pop());
      const data = url.startsWith("data:")
        ? url.split(",")[1]
        : await readBase64(await (await fetch(url)).blob());
      if (activeSessionId !== forkId) return;
      composer.addPicked({ name: a.name, mime: a.mime, bytes: a.bytes, data });
    } catch {
      if (activeSessionId !== forkId) return;
      composer.addPicked({ name: a.name, mime: a.mime, bytes: a.bytes, data: null });
    }
  }
}

// Throws on a refusal (a 409 while a turn runs) so the sidebar's dialog can
// offer to stop the turn; every id the server removed (the session and its
// child agents) then leaves the views. A 404 means another client deleted
// it first, which is the outcome asked for.
async function deleteSession(id, force, discard = false) {
  let result;
  try {
    result = await api.deleteSession(id, force, discard);
  } catch (err) {
    if (err?.status !== 404) throw err;
  }
  for (const gone of result?.deleted ?? [id]) markDeleted(gone);
  // A worktree left in place says where.
  const kept = result?.kept ?? [];
  if (kept.length === 1) flash(`Kept the worktree ${kept[0].path} on ${kept[0].branch}`);
  else if (kept.length > 1) flash(`Kept ${kept.length} worktrees and their branches`);
}

// A session that no longer exists, deleted here or by another client
// (`session.deleted` on the firehose): it is dropped for good. `droppedIds`
// only grows, one id per deleted session for the life of the window:
// pruning it would let a late `session.changed` bring a row back.
const droppedIds = new Set();

function markDeleted(id) {
  notices.drop(id);
  droppedIds.add(id);
  dropSession(id);
  forgetSession(id);
  sessionHistory.drop(id);
  titlebar.setHistory(sessionHistory.canBack, sessionHistory.canForward);
}

// What this client kept for a deleted session: its draft, queue, pending
// steers, Stop mark, turn and read counts, cwd, picker choice and the
// links naming it as a fork's source.
function forgetSession(id) {
  drafts.delete(id);
  queuedBySession.delete(id);
  for (const s of pendingSteers.get(id) ?? []) s.el.remove();
  pendingSteers.delete(id);
  stopping.delete(id);
  seenBySession.delete(id);
  unlinkSource(id);
  cwdBySession.delete(id);
  lastTurnBySession.delete(id);
  // Its `!` terminal and that terminal's event stream.
  shellLines.forget(id);
  // Its kept picker effort goes with its pick.
  dropEffortBefore(id);
  try {
    localStorage.removeItem(pickerStorageKey(id));
  } catch {
    // Storage unavailable: nothing was remembered for it either.
  }
}

// A session's row goes, and when it was the one on screen the row next to
// it opens, or nothing when none is left. Only `markDeleted` marks it
// deleted and forgets its client state: a snapshot that lacks a row may
// have skipped one the server failed to read for a moment, so a later row
// brings it back with its draft, queue and pending steers.
function dropSession(id) {
  if (!sidebar.hasRow(id)) return;
  recordUsage();
  const next = id === activeSessionId ? sidebar.neighbourOf(id) : null;
  const wasActive = id === activeSessionId;
  if (wasActive) drafts.set(id, composer.takeDraft());
  sidebar.removeRow(id);
  paintStartUsage();
  if (!wasActive) {
    rightcol.setSessions(sidebar.lastRows, activeSessionId);
    return;
  }
  if (next) {
    selectSession(next).catch(console.error);
    return;
  }
  showNoSession();
}

// The empty state: no session on screen, every view cleared.
function showNoSession() {
  selectGen += 1;
  activeSessionId = null;
  emitPluginItem("active-session", null, null);
  renderQueue();
  sidebar.select(null);
  els.transcript.innerHTML = "";
  transcript.resetSession(null);
  approval.hide();
  status.reset();
  rightcol.diffPane.close();
  goalBar.update(null);
  rightcol.setSessions(sidebar.lastRows, null);
  rightcol.setActiveSessionForTerminal(null, null);
  header.show(null, null);
  composer.setRunning(false);
  composer.setWaiting(null);
  composer.setCacheHit(null);
}

function onSessionList(rows) {
  recordUsage();
  rows = rows.filter((r) => !droppedIds.has(r.id));
  // A snapshot is the whole list: a row it no longer holds (a reconnect
  // after another client deleted it) leaves the way a `session.deleted`
  // row does, which opens its neighbour when it was the one on screen and
  // closes a delete dialog open on it, but is not marked deleted: the
  // server leaves out a row it could not read just then, and a later
  // snapshot or `session.changed` brings it back.
  const kept = new Set(rows.map((r) => r.id));
  for (const row of sidebar.lastRows) if (!kept.has(row.id)) dropSession(row.id);
  sidebar.setRows(rows);
  paintStartUsage();
  for (const row of rows) streams.row(row);
  rightcol.setSessions(rows, activeSessionId);
  // A snapshot (a reconnect) can land after the session opened: the
  // header's title menu and the composer read its row, not a stale one.
  const active = rows.find((r) => r.id === activeSessionId);
  if (active) showActiveRow(active);
}

// The active session's row, fresh from the server, reaches every view that
// reads it: the header (its title and its menu's Fork), the composer and
// the undo cards.
function showActiveRow(row) {
  header.show(row, sessionCwd(activeSessionId));
  goalBar.update(row);
  composer.setPermissionMode(row.mode);
  composer.setRunning(!!row.running, !!row.awaiting);
  composer.setRateLimits(row.rate_limits);
  composer.setWaiting(row.waiting_until ?? null);
  transcript.undoCards.setBusy(busyReason(row));
}

// "New session" with no project group asks
// for a folder the same way File > Open folder and the sidebar's own folder
// row do, rather than starting a session with no cwd at all.
async function createSession(cwd, options = {}) {
  if (!cwd) {
    // A dialog that failed (not one the user cancelled) rejects; say why in
    // the composer, as its own file picker does.
    try {
      cwd = await api.pickFolder();
    } catch (err) {
      composer.showRefusal("", String(err));
      return;
    }
    if (!cwd) return;
  }
  // The new session form, its capability and,
  // in a git folder, its own worktree.
  const asked = await askNewSession(cwd, options);
  if (!asked) return;
  const id = await api.createSession(asked.capability, cwd, asked.worktree);
  // A worktree session's own folder is its worktree; its row says which.
  if (!asked.worktree) cwdBySession.set(id, cwd);
  // The firehose (already open from boot) delivers this session's own
  // `session.changed` row on its own; no extra `GET /sessions` needed here.
  await selectSession(id);
}

async function openFolder() {
  let cwd;
  try {
    cwd = await api.pickFolder();
  } catch (err) {
    composer.showRefusal("", String(err));
    return;
  }
  if (!cwd) return;
  await createSession(cwd);
}

// An idle plan session the row marks asks first; Start
// fresh sends in a new session of the same folder and route. The choice
// covers this one send, and a cancel keeps the text in the composer.
let resumeAsking = false;
async function sendAfterResumeCheck(text, attachments) {
  const row = sidebar.lastRows.find((r) => r.id === activeSessionId) ?? null;
  const fresh = resumeFresh(row, Math.floor(Date.now() / 1000));
  if (!fresh) return sendText(text, attachments);
  // One card at a time: a second send while it is up waits in the composer.
  if (resumeAsking) return false;
  resumeAsking = true;
  try {
    const answer = await confirmResume();
    if (answer === "resume") return await sendText(text, attachments);
    if (answer !== "fresh") return false;
    // The picked model and effort, the one turn effort and the mode chip
    // ride to the fresh session's first turn, as the terminal's turn does.
    const carry = { choice: pickerChoice, once: turnEffort, mode: turnMode };
    let id;
    try {
      id = await api.createSession(fresh.capability, fresh.cwd);
      if (fresh.cwd) cwdBySession.set(id, fresh.cwd);
      await selectSession(id);
    } catch (err) {
      transcript.apply("error", { message: String(err) });
      return false;
    }
    if (carry.choice) {
      pickerChoice = carry.choice;
      savePickerChoice(id, carry.choice);
    }
    return await sendText(text, attachments, id, false, carry);
  } finally {
    resumeAsking = false;
  }
}

// Resolves `false` when the turn was not accepted, so the composer keeps its
// strip; a refused attachment (the server's 400) is said in the strip itself,
// with the server's own reason, not as a transcript error. `fromQueue`
// (`flushQueue`) resolves `"busy"` on a 409 instead of queueing
// the message again.
async function sendText(text, attachments, id = activeSessionId, fromQueue = false, carry = null) {
  if (!id) return false;
  const active = id === activeSessionId;
  const choice = carry ? carry.choice : active ? pickerChoice : loadPickerChoice(id);
  stopping.delete(id);
  // Noted before the post, since the turn's `route`
  // can arrive on the stream before the post answers.
  // A replayed `route` of that turn reads it again, so it holds until the
  // session's next send.
  const once = carry ? carry.once : active ? turnEffort : null;
  const onceSet = turnEffortSet;
  // `ultrathink` raises this turn alone, below a one turn
  // `/effort`, to the candidate's highest effort, never lowering the
  // picker's or the candidate's configured one.
  const keyword = mentionsUltrathink(text);
  const candidate = keyword && !once ? await nextCandidate(id, choice) : null;
  const fields = turnFields(text, {
    choice,
    once,
    mode: (carry ? carry.mode : active && turnMode) || null,
    efforts: candidate?.efforts ?? [],
    configured: candidate?.effort ?? null,
  });
  if (keyword && active) {
    flash(ultrathinkLine(text, {
      once,
      efforts: candidate?.efforts ?? [],
      raised: fields.ultrathink,
      sent: fields.effort ?? candidate?.effort ?? null,
      model: candidate?.model ?? null,
      loaded: candidate !== null,
    }));
  }
  const oneTurn = once || fields.ultrathink;
  // The kept effort changes only once the post is
  // taken, but a one turn effort's is written before it (the route can
  // land first) and put back as it was when the post fails.
  const prior = effortKept(id) ? { effort: effortBefore.get(id) } : null;
  if (oneTurn) keepEffortBefore(id, choice?.effort ?? null);
  const wrote = effortWrites.get(id);
  try {
    // The picker's own choice rides on every turn as model and effort,
    // whatever it was last set to for this
    // session: the remembered pick, the row's seed, or nothing if the
    // picker was never opened and no route has run.
    const turn = await api.sendTurn(
      id,
      text,
      fields.model ?? undefined,
      fields.effort ?? undefined,
      attachments?.map(({ name, mime, data }) => ({ name, mime, data })),
      // The mode chip's own pick, the same "send
      // nothing until the picker has actually been opened" default the
      // model/effort fields above already use.
      fields.mode ?? undefined,
      fields.provider ?? undefined,
    );
    if (turn && turn.turn) {
      lastTurnBySession.set(id, turn.turn);
    }
    if (!oneTurn) dropEffortBefore(id);
    // `/effort`'s level was this turn's alone.
    // Only the level this post took, and only on the
    // session it was set in; one set on another session meanwhile stays.
    if (once && turnEffortSet === onceSet && id === activeSessionId) {
      turnEffort = null;
      // The chip reads the picker's own effort again.
      composer.setModel(composer.model.name, choice?.effort ?? null, composer.model.provider);
    } else if (once && id === activeSessionId && turnEffort) {
      // A `/effort` set while this post was out stays
      // pending, and the chip reads it.
      composer.setModel(composer.model.name, turnEffort, composer.model.provider);
    }
    // The 202 accepted means the session is now running; the Stop control
    // shows at once rather than waiting for the next `session.changed` row
    // (`onSessionChanged` sets it too, so a slow firehose is still covered).
    if (active) composer.setRunning(true);
    return true;
  } catch (err) {
    // The turn never started: its route never comes, and the effort stays
    // set for the next send.
    // Sweep closing set: an error the server never answered (the network)
    // may hide a post it took, whose route then needs the kept effort, so
    // only an answered failure puts the earlier value back.
    if (oneTurn && /\b[1-5]\d\d\b/.test(String(err)) && effortWrites.get(id) === wrote) {
      if (prior) keepEffortBefore(id, prior.effort);
      else dropEffortBefore(id);
    }
    // A 409 means a turn runs after all (one this client did not
    // see start, or a steer's next turn), so the message waits in the queue.
    if (/\b409\b/.test(String(err))) {
      if (fromQueue) return "busy";
      queueMessage(id, { text, attachments });
      return true;
    }
    if (!active) {
      console.error("queued message not sent", err);
      return false;
    }
    const refused = attachments?.length ? serverError(String(err), 400) : null;
    if (refused) composer.showRefusal("", refused);
    else transcript.apply("error", { message: String(err) });
    return false;
  }
}

// The `error` field of a failed call's JSON body when its status is
// `status`: both `devJson` and the Tauri client name the status then the
// body in their message.
function serverError(message, status) {
  if (!message.includes(String(status))) return null;
  const match = /\{"error":\s*("(?:[^"\\]|\\.)*")\}/.exec(message);
  if (!match) return null;
  try {
    return JSON.parse(match[1]);
  } catch {
    return null;
  }
}

api.onFocusInput(() => composer.focus());

// A server that could not start is said in the window, with the reason
// and a Retry, instead of a blank session list that retries in silence.
// `stopped`: a running server the supervisor gave up
// restarting; the page is already booted, so Retry only starts the server
// again, whose address every open stream follows.
function showServerBanner(message, stopped = false) {
  let banner = document.getElementById("server-banner");
  if (!banner) {
    banner = document.createElement("div");
    banner.id = "server-banner";
    banner.setAttribute("role", "alert");
    document.body.prepend(banner);
  }
  banner.innerHTML = "";
  const text = document.createElement("span");
  text.textContent = stopped ? message : `omnix serve did not start: ${message}`;
  const retry = document.createElement("button");
  retry.type = "button";
  retry.textContent = "Retry";
  retry.addEventListener("click", async () => {
    retry.disabled = true;
    await api.retryServer().catch(() => {});
    if (stopped) {
      const status = await api.serverStatus().catch(() => ({ error: null }));
      if (status.error) showServerBanner(status.error, status.connected);
      else banner.remove();
      return;
    }
    banner.remove();
    boot();
  });
  banner.append(text, retry);
  if (stopped) {
    const logs = document.createElement("button");
    logs.type = "button";
    logs.textContent = "Open logs";
    logs.addEventListener("click", () => api.openLogs());
    banner.append(logs);
  }
}

api.onServerChange(({ error }) => {
  if (error) showServerBanner(error, true);
  else document.getElementById("server-banner")?.remove();
});

let accountAskedAt = 0;
function askAccount() {
  if (Date.now() - accountAskedAt < 5000) return;
  accountAskedAt = Date.now();
  api.account().then((a) => sidebar.setAccount(a)).catch(() => {});
}

// Settings says a sign in finished or a sign out ran, so
// the footer asks at once, past the focus throttle.
window.addEventListener("omnix:account-changed", () => {
  accountAskedAt = 0;
  askAccount();
});

async function boot() {
  const status = await api.serverStatus().catch(() => ({ connected: true, error: null }));
  if (!status.connected && status.error) {
    showServerBanner(status.error);
    return;
  }
  document.getElementById("server-banner")?.remove();
  // Apart from the rest: the server asks each CLI how it is signed in,
  // which can take seconds, and the row fills in when it answers. Asked
  // again when the window regains focus (a login or logout in the CLI
  // meanwhile), at most once every few seconds.
  askAccount();
  window.addEventListener("focus", askAccount);
  try {
    // Plugin bundles load beside the first
    // transcript, never ahead of it (one slow plugin held it up to 5 s). A
    // plugin item a replay drew before its plugin ran reads as the generic
    // card, and the plugin's start draws it again with its own renderer
    // (`redrawItems`), its slots with it.
    loadPlugins().catch((err) => console.error("plugins failed to load", err));
    const [rows, healthInfo] = await Promise.all([
      sidebar.refresh(),
      api.health().catch(() => null),
    ]);
    sidebar.setHealth(healthInfo);
    rightcol.setSessions(rows, activeSessionId);
    // The newest top level session, the first row the sidebar lists.
    const newest = [...rows].reverse().find((r) => !r.parent) ?? rows[rows.length - 1];
    if (newest) {
      await selectSession(newest.id);
    }
  } catch (err) {
    // A server that failed to start says so through every command's error;
    // a server still starting is retried shortly rather than shown as a
    // dead sessions list.
    if (String(err).includes("did not start")) {
      showServerBanner(String(err).replace(/^.*did not start: /, ""));
      return;
    }
    setTimeout(boot, 500);
    return;
  }
  // The server wide firehose (wired into the built app
  // by the `events_all` Tauri command): its own
  // `session.list` snapshot supersedes the `GET /sessions` call just above
  // as soon as it arrives, and every `session.changed` row after keeps the
  // sidebar, the right column and the active session's header title current
  // without this client ever polling `GET /sessions` again, in the app the
  // same as in dev.
  // Plugins hear every session's row changes and deletions.
  const changed = (row) => (emitPluginItem("session.changed", row, row?.id), onSessionChanged(row));
  const deleted = ({ id }) => (emitPluginItem("session.deleted", { id }, id), markDeleted(id));
  api.openSessionsStream(onSessionList, changed, deleted, onModFrame).catch((err) => {
    console.error("the sessions stream ended", err);
  });
  // The link the app started with, once the sessions are listed.
  window.__TAURI__?.core?.invoke("deep_link_take").then(followLink, () => {});
}

// A phone that has not paired yet shows `pair.js`'s panel instead.
if (!api.unpaired) boot();

// Why a row's Undo waits, in the server's own 409 words; "" when idle.
function busyReason(row) {
  if (row?.awaiting) return "a turn is waiting for approval";
  return row?.running ? "a turn is running" : "";
}

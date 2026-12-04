// The exec card helpers, shared by transcript.js and approval.js:
// which tools are commands, one result's outcome, the head and tail
// preview with its toggle, the ANSI parser and row wrapping, and the
// command box's argv quoting and shell colouring.

import { isWide } from "./width.js";

// The tools whose card is a command and its output, Omnix's own
// `run_command` (and the claude_code route's bridged `mcp__omnix__` twin),
// Claude Code's `Bash`/`PowerShell`, and Codex's `command_execution` item.
const EXEC_TOOLS = new Set(["Bash", "PowerShell", "run_command", "mcp__omnix__run_command", "command_execution"]);

export function isExecTool(name) {
  return EXEC_TOOLS.has(name);
}

// A header, a running line or a rail row reads a word, never an internal
// key (the Claude desktop app titles its card "Bash"): Omnix's own argv runner and Codex's
// item read "Shell". Omnix's own readers take Codex's words,
// and its patch tool and Codex's `file_change` item Claude Code's.
const TOOL_LABELS = {
  run_command: "Shell",
  mcp__omnix__run_command: "Shell",
  command_execution: "Shell",
  read_file: "Read",
  list_dir: "List",
  grep_files: "Search",
  apply_patch: "Edit",
  file_change: "Edit",
};

export function toolDisplayName(name) {
  // A bridged `mcp__omnix__` call reads as its bare twin.
  const bare = typeof name === "string" ? name.replace(/^mcp__omnix__/, "") : name;
  return TOOL_LABELS[name] ?? TOOL_LABELS[bare] ?? name;
}

// A `run_command` result as older logs hold it: the JSON text of
// `{exit_code, stdout, stderr}` (or `timed_out`, `spawn_error`), recognised
// by those keys alone so a command that merely prints JSON stays its text.
const LEGACY_KEYS = new Set(["exit_code", "stdout", "stderr", "timed_out", "spawn_error"]);

function legacyRunCommand(text) {
  if (!text.trimStart().startsWith("{")) return null;
  let value;
  try {
    value = JSON.parse(text);
  } catch {
    return null;
  }
  if (value == null || typeof value !== "object" || Array.isArray(value)) return null;
  const keys = Object.keys(value);
  if (!keys.every((key) => LEGACY_KEYS.has(key))) return null;
  if (!["stdout", "stderr", "timed_out", "spawn_error"].some((key) => key in value)) return null;
  return value;
}

// One exec result's `{text, code, failed}`, whatever shape logged it:
// `run_command`'s plain text beside `exit_code` (docs/omnix.md 4.10), a Claude Code
// `Bash` string whose first line is "Exit code N" on a failure, the bridged
// `mcp__omnix__run_command`'s MCP text blocks, a Codex `command_execution`
// item (`aggregated_output`, `exit_code`, `status`), or a `run_command`
// body as older logs hold it (`legacyRunCommand`). The verdict is the server's: a
// result that carries `exit_code` (every current writer) fails
// exactly when it logged `is_error`, the code only labels it; an older one
// with no `exit_code` fails on a nonzero code read out of its output.
export function execOutcome(name, content, exitCode, isError) {
  let code = typeof exitCode === "number" ? exitCode : null;
  let failed = null;
  let text;
  if (content != null && typeof content === "object" && !Array.isArray(content)) {
    if (code == null && typeof content.exit_code === "number") code = content.exit_code;
    if (content.status === "failed") failed = true;
    text = typeof content.aggregated_output === "string" ? content.aggregated_output : "";
  } else {
    text = Array.isArray(content)
      ? content
          .filter((block) => block && block.type === "text" && typeof block.text === "string")
          .map((block) => block.text)
          .join("\n")
      : typeof content === "string"
        ? content
        : String(content ?? "");
    // Either name of Omnix's runner: the bridged twin's CLI report carries
    // the same older body in its text blocks.
    const runner = name === "run_command" || name === "mcp__omnix__run_command";
    const legacy = code == null && runner ? legacyRunCommand(text) : null;
    if (legacy) {
      if (typeof legacy.exit_code === "number") code = legacy.exit_code;
      if (legacy.timed_out || legacy.spawn_error) failed = true;
      const parts = [legacy.timed_out ? "Timed out" : null, legacy.stdout, legacy.stderr, legacy.spawn_error];
      text = parts
        .filter((part) => typeof part === "string" && part !== "")
        .map((part) => part.replace(/\r?\n$/, ""))
        .join("\n");
    }
  }
  // The "Exit code N" lead is the failure's own header line, so it moves
  // into the card's header; a successful command's output that happens to
  // start with those words keeps them.
  const lead = /^Exit code (-?\d+)\r?(\n|$)/.exec(text);
  if (lead) {
    const n = Number(lead[1]);
    if (code == null && isError) code = n;
    if (n !== 0 && n === code) text = text.slice(lead[0].length);
  }
  if (typeof exitCode === "number") failed = isError;
  else if (failed == null) failed = code != null ? code !== 0 : isError;
  return { text, code, failed };
}

// The "… +N lines" / "Show less" toggle every folded result shares, tied
// to the element it folds by `aria-controls`: calls `render(expanded,
// button)` now, on each click and on `button.redraw()`, the card itself
// never folding; `render` returns the folded label.
let resultMoreIds = 0;

function resultMore(controls, render) {
  const more = document.createElement("button");
  more.type = "button";
  more.className = "result-more";
  if (!controls.id) controls.id = `result-more-${++resultMoreIds}`;
  more.setAttribute("aria-controls", controls.id);
  let expanded = false;
  const apply = () => {
    const label = render(expanded, more);
    more.textContent = expanded ? "Show less" : label;
    more.setAttribute("aria-expanded", String(expanded));
  };
  more.addEventListener("click", (e) => {
    e.stopPropagation();
    expanded = !expanded;
    apply();
  });
  more.redraw = apply;
  apply();
  return more;
}

// Codex's exec cell preview (`exec_cell/render.rs:43`, TOOL_CALL_MAX_LINES =
// 5, the head and tail split at 304-307): an output over ten rows shows its
// first and last five with "… +N lines" between them, a button that expands
// the same card in place (and folds it back); ten rows or fewer show whole.
// Like Codex, rows are counted after wrapping at the box's real width
// (`execColumns`, redrawn on resize) and called lines, so the preview is ten
// rows on screen at any size and a minified one-line file previews as ten
// rows rather than a wall of text. ANSI colour is rendered from the parsed
// segments (`parseAnsi`), never shown raw. The server's middle truncation
// banner (docs/omnix.md 4.10) becomes a muted `… N lines not kept` marker, and the
// toggle's one count takes in those lines too.
const EXEC_PREVIEW_LINES = 5;
const EXEC_FALLBACK_COLUMNS = 100;
export const TRUNCATION_BANNER = /^Warning: truncated output \(original size: (\d+) bytes, (\d+) lines dropped\)/;

// Redraws each exec preview whose box changed width (one shared observer),
// and every one once a font finishes loading, since a row measured in the
// fallback mono is the wrong width once IBM Plex Mono arrives. Redraws wait
// for one animation frame per batch, as app.js's narrow check does: a
// preview swapped inside the observer callback can toggle the transcript's
// scrollbar, change the observed width and feed the loop.
const execPending = new Set();
let execFrame = 0;
function execSchedule(wraps) {
  wraps.forEach((wrap) => execPending.add(wrap));
  if (execFrame) return;
  execFrame = requestAnimationFrame(() => {
    execFrame = 0;
    const wraps = [...execPending];
    execPending.clear();
    // A card a session switch or a clear removed is reported once more as
    // it leaves the page (its size drops to zero): stop watching it then.
    wraps.forEach((wrap) => (wrap.isConnected ? wrap.execRedraw?.() : execResize?.unobserve(wrap)));
  });
}
const execResize =
  typeof ResizeObserver === "function"
    ? new ResizeObserver((entries) => execSchedule(entries.map((entry) => entry.target)))
    : null;
globalThis.document?.fonts?.addEventListener?.("loadingdone", () => {
  execSchedule(document.querySelectorAll(".exec-output"));
});

// How many mono characters fit on one row of `pre`, or `null` before it is
// laid out.
function execColumns(pre) {
  const style = getComputedStyle(pre);
  const width = pre.clientWidth - parseFloat(style.paddingLeft) - parseFloat(style.paddingRight);
  if (!(width > 0)) return null;
  const probe = document.createElement("span");
  probe.textContent = "0".repeat(64);
  probe.style.cssText = "position:absolute;visibility:hidden;white-space:pre";
  pre.appendChild(probe);
  const charWidth = probe.getBoundingClientRect().width / 64;
  probe.remove();
  return charWidth > 0 ? Math.max(1, Math.floor(width / charWidth)) : null;
}

// The line where the server cut `text` and the lines it dropped, or `null`.
// A banner line counts only when the server can have written it: the
// original size it states is larger than what is left. That holds under any
// `output_cap_bytes` a run sets, where a fixed 16 KiB threshold missed a
// smaller cap's banner and showed it raw. The server always keeps a head and
// a tail around its one banner (`truncate.rs`), halving the budget between
// them, so a banner line on the first or last line is the command's own, and
// of several (a cut `cat` of an older omnix log) the one nearest the middle
// byte is the server's. A command's banner line in the middle of an output
// the server never cut still reads as a cut: only a flag on the result
// could tell the two apart, and it changes the display alone.
function serverCut(lines, text) {
  const encoder = new TextEncoder();
  const bytes = encoder.encode(text).length;
  let best = null;
  let before = 0;
  for (let at = 0; at < lines.length; at++) {
    const line = lines[at].map((segment) => segment.text).join("");
    const match = at > 0 && at < lines.length - 1 ? TRUNCATION_BANNER.exec(line) : null;
    if (match && Number(match[1]) > bytes) {
      const off = Math.abs(bytes - 2 * before);
      if (!best || off < best.off) best = { at, dropped: Number(match[2]), off };
    }
    before += encoder.encode(line).length + 1;
  }
  return best && { at: best.at, dropped: best.dropped };
}

// The harness's own words about a command, not the command's: a muted sans
// note where the output would be, never a line in the output box.
export function execNote(text) {
  const wrap = document.createElement("div");
  wrap.className = "tool-result-body exec-output";
  const note = document.createElement("p");
  note.className = "exec-note";
  note.textContent = text;
  wrap.appendChild(note);
  return wrap;
}

// The rows a folded preview hides: with no server cut, every row past the
// first and last five of one list; with a cut (`tailCount` set), each side
// hides only what its own preview leaves, since a short head shows fewer
// than five rows and never lends the rest to the tail.
export function previewHidden(headCount, tailCount = null) {
  if (tailCount == null) return Math.max(0, headCount - 2 * EXEC_PREVIEW_LINES);
  const past = (count) => Math.max(0, count - EXEC_PREVIEW_LINES);
  return past(headCount) + past(tailCount);
}

// The folded preview's toggle, `… +N lines`, one line said as one.
export function moreLabel(count) {
  return `… +${count} ${count === 1 ? "line" : "lines"}`;
}

export function renderExecOutput(text) {
  const lines = parseAnsi(text.replace(/\r?\n$/, ""));
  if (lines.length === 1 && lines[0].every((segment) => segment.text === "")) return execNote("No output");
  const wrap = document.createElement("div");
  wrap.className = "tool-result-body exec-output";
  const cut = serverCut(lines, text);
  const bannerAt = cut ? cut.at : -1;
  const dropped = cut ? cut.dropped : 0;
  if (cut) lines[bannerAt] = [{ text: `… ${dropped} lines not kept`, cls: "exec-muted" }];
  const head = document.createElement("pre");
  const tail = document.createElement("pre");
  const scroll = document.createElement("div");
  scroll.className = "exec-scroll";
  const full = document.createElement("pre");
  scroll.appendChild(full);
  let columns = EXEC_FALLBACK_COLUMNS;
  // The toggle's neighbours change around it, never the toggle itself: a
  // button taken out of the page drops its focus, and a keyboard user could
  // expand the output but never fold it back.
  const around = (button, before, after) => {
    if (button.parentNode !== wrap) wrap.replaceChildren(button);
    for (const node of [...wrap.childNodes]) if (node !== button) node.remove();
    button.before(...before);
    button.after(...after);
  };
  const headLines = bannerAt >= 0 ? lines.slice(0, bannerAt) : lines;
  const tailLines = bannerAt >= 0 ? lines.slice(bannerAt + 1) : lines;
  const more = resultMore(wrap, (expanded, button) => {
    // Counted, not built: a near-cap output redraws on every resize, and
    // only the preview's own ten rows are ever drawn from wrapped lines.
    const rowsIn = (part) => part.reduce((n, line) => n + rowCount(line, columns), 0);
    const hidden = previewHidden(rowsIn(headLines), bannerAt >= 0 ? rowsIn(tailLines) : null);
    if (hidden <= 0) {
      // Everything kept fits: the whole output, banner and all, no toggle.
      if (!full.hasChildNodes()) fillAnsiLines(full, lines);
      wrap.replaceChildren(full);
      return "";
    }
    if (expanded) {
      if (!full.hasChildNodes()) fillAnsiLines(full, lines);
      scroll.replaceChildren(full);
      around(button, [scroll], []);
      return "";
    }
    fillAnsiLines(head, edgeRows(headLines, columns, false));
    fillAnsiLines(tail, edgeRows(tailLines, columns, true));
    around(button, [head], [tail]);
    return moreLabel(hidden + dropped);
  });
  // Measured on whichever `pre` is showing; every one shares the box's width.
  wrap.execRedraw = () => {
    const pre = wrap.querySelector("pre");
    const measured = pre ? execColumns(pre) : null;
    if (measured == null || measured === columns) return;
    columns = measured;
    more.redraw();
  };
  execResize?.observe(wrap);
  return wrap;
}

// How many rows `wrapRow` cuts `line` into, without building them:
// printable ASCII is one column a character, so only a line holding
// anything else walks its characters.
function rowCount(line, width) {
  const text = line.map((segment) => segment.text).join("");
  if (/^[\x20-\x7e]*$/.test(text)) return Math.max(1, Math.ceil(text.length / width));
  return wrapRow(line, width).length;
}

// The preview's first (or, `fromEnd`, last) rows of `lines`, wrapping only
// the lines those rows come from.
function edgeRows(lines, width, fromEnd) {
  const rows = [];
  for (let i = 0; i < lines.length && rows.length < EXEC_PREVIEW_LINES; i++) {
    const line = lines[fromEnd ? lines.length - 1 - i : i];
    if (fromEnd) rows.unshift(...wrapRow(line, width));
    else rows.push(...wrapRow(line, width));
  }
  return fromEnd ? rows.slice(-EXEC_PREVIEW_LINES) : rows.slice(0, EXEC_PREVIEW_LINES);
}

// One line's segments cut into rows of at most `width` columns, by code
// point so a surrogate pair is never split, a wide character counted as
// two columns and a tab expanded to the next multiple of eight.
function wrapRow(line, width) {
  const rows = [[]];
  let used = 0;
  for (const segment of line) {
    let piece = "";
    const flush = () => {
      if (piece) rows[rows.length - 1].push({ text: piece, cls: segment.cls });
      piece = "";
    };
    for (const ch of segment.text) {
      let text = ch;
      let cols = isWide(ch.codePointAt(0)) ? 2 : 1;
      if (used > 0 && used + cols > width) {
        flush();
        rows.push([]);
        used = 0;
      }
      if (ch === "\t") {
        cols = Math.min(8 - (used % 8), width - used);
        text = " ".repeat(cols);
      }
      piece += text;
      used += cols;
    }
    flush();
  }
  return rows;
}

// A blank last row gets one more newline: a `pre` draws no row for the
// newline it ends on, so a blank fifth head row or last tail row would
// otherwise vanish and the preview would show nine.
function fillAnsiLines(pre, lines) {
  pre.textContent = "";
  lines.forEach((segments, i) => {
    if (i > 0) pre.appendChild(document.createTextNode("\n"));
    for (const { text, cls } of segments) {
      if (!cls) {
        pre.appendChild(document.createTextNode(text));
        continue;
      }
      const span = document.createElement("span");
      span.className = cls;
      span.textContent = text;
      pre.appendChild(span);
    }
  });
  const last = lines[lines.length - 1];
  if (lines.length > 1 && last.every((segment) => segment.text === "")) {
    pre.appendChild(document.createTextNode("\n"));
  }
}

// The ANSI hues onto the app's own measured tokens (transcript.css's
// `.ansi-*`, each 4.5:1 or better on the card's `--ground` in both themes): red,
// green, yellow, blue and cyan take `--danger`, `--ok`, `--wait` and
// `--info`; black, magenta, white and grey keep the output's own ink, since
// no measured token fits them. Bright and normal read the same.
const ANSI_HUES = { 1: "ansi-red", 2: "ansi-green", 3: "ansi-yellow", 4: "ansi-blue", 6: "ansi-blue" };

function hue256(index) {
  if (index === 196) return ANSI_HUES[1];
  return index >= 0 && index < 16 ? (ANSI_HUES[index % 8] ?? null) : null;
}

// CSI (final byte @ to ~), OSC (ended by BEL or ST, or never), then any
// other ECMA-48 escape, intermediates and all (`tput sgr0`'s `ESC ( B`,
// DECSC's `ESC 7`, keypad mode's `ESC =`), and last a lone ESC.
// An OSC never crosses a newline: one a byte cut left unterminated (a split
// OSC 8 link) drops the rest of its own line, never the lines after it.
const ANSI_ESCAPE = /\x1b\[([0-?]*)[ -/]*([@-~])|\x1b\][^\x07\x1b\n]*(?:\x07|\x1b\\)?|\x1b[ -/]*[0-~]|\x1b/g;

// Splits `text` into lines of `{text, cls}` segments, carrying SGR state
// (bold, foreground) across lines so a tail preview still starts in the
// right colour, and dropping every other escape (cursor moves, OSC titles
// and links) so none is ever shown raw. A line a bare carriage return
// redrew (a progress bar) keeps only its last redraw, as a terminal shows it.
function parseAnsi(raw) {
  const text = raw
    .split("\n")
    .map((line) => line.replace(/\r$/, "").split("\r").pop())
    .join("\n");
  const lines = [[]];
  let bold = false;
  let hue = null;
  const push = (chunk) => {
    chunk.split("\n").forEach((part, i) => {
      if (i > 0) lines.push([]);
      if (part === "") return;
      const cls = [bold ? "ansi-bold" : "", hue ?? ""].filter(Boolean).join(" ");
      lines[lines.length - 1].push({ text: part, cls });
    });
  };
  let last = 0;
  for (const m of text.matchAll(ANSI_ESCAPE)) {
    push(text.slice(last, m.index));
    last = m.index + m[0].length;
    if (m[2] !== "m") continue;
    // Semicolons part the parameters; a colon group (`38:2::255:0:0`, the
    // ITU form) is one parameter with its own sub-parameters.
    const params = m[1] === "" ? ["0"] : m[1].split(";");
    const codes = params.map((param) => Number(param.split(":")[0]));
    for (let i = 0; i < codes.length; i++) {
      const c = codes[i];
      if (c === 0) {
        bold = false;
        hue = null;
      } else if (c === 1) bold = true;
      else if (c === 22) bold = false;
      else if (c === 39) hue = null;
      else if (c >= 30 && c <= 37) hue = ANSI_HUES[c - 30] ?? null;
      else if (c >= 90 && c <= 97) hue = ANSI_HUES[c - 90] ?? null;
      else if (c === 38 || c === 48) {
        // 256-colour or truecolour, in the semicolon form or the colon
        // group. A 256-colour index that names one of the sixteen system
        // colours, or 196 (pure red, npm's), takes the same token its
        // 16-colour code would; any other index or a truecolour value
        // leaves the hue as it was rather than drawing an unmeasured colour.
        const sub = params[i].split(":");
        const args = sub.length > 1 ? sub.slice(1).map(Number) : codes.slice(i + 1, i + 3);
        if (sub.length === 1) i += codes[i + 1] === 5 ? 2 : codes[i + 1] === 2 ? 4 : 1;
        if (c === 38 && args[0] === 5) hue = hue256(args[1]) ?? hue;
      }
    }
  }
  push(text.slice(last));
  return lines;
}

// The command text a `Bash`/`run_command` input carries, argv joined the
// way a shell reads it back (`argvLine`), the one line the card and the
// approval card both show; `null` when the input has no command at all, so
// the caller can fall back to its key-value field list.
export function commandText(input) {
  const command = input?.command;
  if (command == null) return null;
  return Array.isArray(command) ? argvLine(command) : String(command);
}

// An argv array as one shell line: a word holding a space or a shell
// character is quoted, so `["sh", "-c", "seq 1 5; exit 1"]` reads
// `sh -c "seq 1 5; exit 1"`, the command that would run, not a different one.
export function argvLine(argv) {
  return argv
    .map((word) => {
      word = String(word);
      if (word !== "" && !/[^\w@%+=:,./~-]/.test(word)) return word;
      if (!/["\\$`]/.test(word)) return `"${word}"`;
      if (!word.includes("'")) return `'${word}'`;
      return `"${word.replace(/["\\$`]/g, "\\$&")}"`;
    })
    .join(" ");
}

// The expanded tool-call card's command block, an inset darker
// box, mono, wrapped with a hanging indent so a wrapped line never reads as
// a second command, and a tiny hand-written highlighter: the command word
// in `--info` (the first word of every pipeline stage, as the Claude desktop app colours
// git, wc and head alike), a quoted string in `--ok`, a `$VAR` in `--wait`,
// and flags in the command's own ink. The leading "$ " itself is CSS
// (`::before` on the `<pre>`), so it is never selected along with the
// command text when a reader copies it by hand.
export function renderCommandBlock(command) {
  const wrap = document.createElement("div");
  wrap.className = "command-block";
  const pre = document.createElement("pre");
  pre.innerHTML = highlightShellLine(command);
  wrap.appendChild(pre);
  return wrap;
}

// A small scanner, not a whitespace split, so quotes hold a span whole:
// `'line %g'` is one string, `"$WT/x"` a string with its variable inside,
// a stage joined with no spaces (`test;echo`, `src|head`) still starts a
// new command word, and a leading `NAME=value` reads the name in ink and
// the value as a string, leaving the blue to the command after it.
const SHELL_VAR = /^\$(\{[^}]*\}|[A-Za-z_][A-Za-z0-9_]*|[0-9@*#?$!-])/;
const SHELL_OPERATOR = /^(\|\||&&|\||;)/;
const SHELL_ASSIGNMENT = /^[A-Za-z_][A-Za-z0-9_]*=/;

export function highlightShellLine(command) {
  const src = String(command);
  const esc = (text) => text.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
  const span = (cls, text) => (cls ? `<span class="${cls}">${esc(text)}</span>` : esc(text));
  // A double-quoted string, its variables in `--wait` inside the `--ok`.
  const doubleQuoted = (text) =>
    `<span class="tok-string">${text
      .split(/(\$(?:\{[^}]*\}|[A-Za-z_][A-Za-z0-9_]*))/)
      .map((part, k) => (k % 2 ? span("tok-var", part) : esc(part)))
      .join("")}</span>`;
  let out = "";
  let i = 0;
  let stageStart = true;
  while (i < src.length) {
    const rest = src.slice(i);
    const space = /^\s+/.exec(rest);
    if (space) {
      out += space[0];
      i += space[0].length;
      continue;
    }
    const op = SHELL_OPERATOR.exec(rest);
    if (op) {
      out += esc(op[0]);
      i += op[0].length;
      stageStart = true;
      continue;
    }
    const assignment = stageStart ? SHELL_ASSIGNMENT.exec(rest) : null;
    if (assignment) {
      out += esc(assignment[0]);
      i += assignment[0].length;
    }
    const bare = assignment ? "tok-string" : stageStart ? "tok-keyword" : "";
    // One word: up to whitespace or an operator outside quotes.
    while (i < src.length && !/\s/.test(src[i]) && !SHELL_OPERATOR.test(src.slice(i))) {
      const c = src[i];
      if (c === "'") {
        const end = src.indexOf("'", i + 1);
        const stop = end < 0 ? src.length : end + 1;
        out += span("tok-string", src.slice(i, stop));
        i = stop;
        continue;
      }
      if (c === '"') {
        let j = i + 1;
        while (j < src.length && src[j] !== '"') j += src[j] === "\\" ? 2 : 1;
        const stop = Math.min(j + 1, src.length);
        out += doubleQuoted(src.slice(i, stop));
        i = stop;
        continue;
      }
      const variable = c === "$" ? SHELL_VAR.exec(src.slice(i)) : null;
      if (variable) {
        out += span("tok-var", variable[0]);
        i += variable[0].length;
        continue;
      }
      // Plain text up to the next quote, variable, space or operator; a
      // backslash takes the character after it along.
      let j = i;
      do {
        j += src[j] === "\\" ? 2 : 1;
      } while (j < src.length && !/[\s'"$|;]/.test(src[j]) && !src.startsWith("&&", j));
      out += span(bare, src.slice(i, Math.min(j, src.length)));
      i = Math.min(j, src.length);
    }
    if (!assignment) stageStart = false;
  }
  return out;
}

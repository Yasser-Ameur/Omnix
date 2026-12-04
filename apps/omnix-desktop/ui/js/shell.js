// `!` lines: a composer line starting with `!` runs the rest in
// the session's own terminal, the pty `POST /sessions/{id}/terminals`
// opens, kept open across lines so a `cd` holds for the next one, and its
// card is logged through `POST /sessions/{id}/shell` (`tui_routes::shell`),
// which runs nothing itself. The transcript draws the card from that
// `shell` item alone, so a line the terminal client ran shows here too.
//
// A port of the terminal client's runner (`apps/omnix/src/tui/shell.rs`),
// kept to its shape so both clients read a pty the same way: a pty mixes
// the shell's prompt, the echo of what was typed and the command's output,
// so the command is written between two marker lines the shell prints
// itself, each built so the echoed text never holds the marker whole
// (`'OMNIX-BEG''IN-7'` prints `OMNIX-BEGIN-7`); the escapes are dropped
// and the output read between the printed markers, the exit code after the
// second.

import { b64decode, b64encode } from "./terminal.js";

const MARK = "OMNIX-";

// The most characters one line keeps of what the pty printed: the first
// `HEAD_KEEP` (where the start marker is) and the newest `TAIL_KEEP`.
const HEAD_KEEP = 256 * 1024;
const TAIL_KEEP = 4 * 1024 * 1024;

// How long an end marker waits for its code to arrive in a later chunk.
const END_GRACE_MS = 500;

// What a card's body may take of the server's 64 KiB body cap, and the
// output cap the server keeps (`tui_routes::SHELL_OUTPUT_CAP`).
const BODY_ROOM = 60 * 1024;
const OUTPUT_CAP = 16 * 1024;

// The family of the shell the terminal route named, by its file name.
export function familyOf(shell) {
  const name = String(shell ?? "").split(/[/\\]/).pop().toLowerCase().replace(/\.exe$/, "");
  if (name === "pwsh" || name === "powershell") return "powershell";
  if (name === "cmd") return "cmd";
  return "posix";
}

// What a freshly opened terminal is sent first, so the wrapper lines never
// land in the shell's own history file.
export function setup(family) {
  if (family === "powershell") return "try { Set-PSReadLineOption -HistorySaveStyle SaveNothing } catch {}\r";
  if (family === "posix") return "unset HISTFILE\r";
  return "";
}

// The text that runs `command` between the two markers. The command sits
// on its own line inside a group, so a trailing comment or a line break in
// it never swallows the end marker.
export function script(family, command, nonce) {
  const body = String(command).replace(/\r\n/g, "\r").replace(/\n/g, "\r");
  if (family === "powershell") {
    return `Write-Output ('${MARK}BEG'+'IN-${nonce}'); $global:LASTEXITCODE = 0; . {\r${body}\r}; $omnixOk = $?; Write-Output ('${MARK}EN'+'D-${nonce}:' + $(if ($LASTEXITCODE) { $LASTEXITCODE } elseif (-not $omnixOk) { 1 } else { 0 }))\r`;
  }
  if (family === "cmd") {
    return `echo ${MARK}BEG^IN-${nonce} & (\r${body}\r) & call echo ${MARK}EN^D-${nonce}:%^errorlevel%\r`;
  }
  return `printf '%s\\n' '${MARK}BEG''IN-${nonce}'; {\r${body}\r}; printf '%s\\n' "${MARK}EN""D-${nonce}:$?"\r`;
}

// `raw` as plain lines: a CSI sequence dropped (a cursor move to a row as a
// line break, a cursor forward as that many spaces), an OSC sequence
// dropped to its end, any other escape dropped with the character after
// it, `\r\n` read as one break, and a line a lone `\r` redrew keeping only
// its last draw.
export function strip(raw) {
  let out = "";
  const s = String(raw);
  for (let i = 0; i < s.length; i++) {
    const c = s[i];
    if (c !== "\u001b") {
      out += c;
      continue;
    }
    const next = s[++i];
    if (next === "[") {
      let params = "";
      let fin = null;
      while (++i < s.length) {
        const ch = s[i];
        if (ch >= "@" && ch <= "~") {
          fin = ch;
          break;
        }
        params += ch;
      }
      if (fin === "H" || fin === "f") out += "\n";
      else if (fin === "C") out += " ".repeat(Math.min(Number.parseInt(params, 10) || 1, 400));
    } else if (next === "]") {
      while (++i < s.length) {
        if (s[i] === "\u0007") break;
        if (s[i] === "\u001b") {
          i++;
          break;
        }
      }
    }
  }
  return out
    .replace(/\r\n/g, "\n")
    .split("\n")
    .map((line) => line.split("\r").pop().trimEnd())
    .join("\n");
}

// What line `nonce` printed so far in `plain` (`strip`'s): whether its
// start marker came, the lines after it, and `ended`, the exit code once
// its end marker came (null for an end marker with no code, absent before).
export function readMarkers(plain, nonce) {
  const begin = `${MARK}BEGIN-${nonce}`;
  const end = `${MARK}END-${nonce}:`;
  const out = { begun: false, output: "" };
  const lines = [];
  for (const line of plain.split("\n")) {
    const trimmed = line.trim();
    if (!out.begun) {
      out.begun = trimmed === begin;
      continue;
    }
    if (trimmed.startsWith(end)) {
      const code = trimmed.slice(end.length).trim();
      out.ended = /^-?\d+$/.test(code) ? Number(code) : null;
      break;
    }
    lines.push(line);
  }
  while (lines.length && !lines[lines.length - 1].trim()) lines.pop();
  out.output = lines.length ? `${lines.join("\n")}\n` : "";
  return out;
}

// 32 hex digits from the platform's random source, so a command that
// prints a marker can never end its line early or fake its code.
function freshNonce() {
  const bytes = new Uint8Array(16);
  globalThis.crypto.getRandomValues(bytes);
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

const encoder = new TextEncoder();
const byteLength = (text) => encoder.encode(text).length;
const banner = (stated, dropped) => `Warning: truncated output (original size: ${stated} bytes, ${dropped} lines dropped)`;

// Rust's `str::lines`: split on `\n`, a `\r` before it dropped, no empty
// line after a final newline.
function rustLines(text) {
  if (text === "") return [];
  const parts = text.split("\n");
  const last = parts.pop();
  const lines = parts.map((line) => (line.endsWith("\r") ? line.slice(0, -1) : line));
  if (last !== "") lines.push(last);
  return lines;
}

// `take_head` and `take_tail`: whole lines, each costing its bytes and a
// newline, while they fit `budget`.
function takeLines(lines, budget, fromEnd) {
  let used = 0;
  const out = [];
  for (let i = 0; i < lines.length; i++) {
    const line = lines[fromEnd ? lines.length - 1 - i : i];
    const cost = byteLength(line) + 1;
    if (used + cost > budget) break;
    used += cost;
    out.push(line);
  }
  if (fromEnd) out.reverse();
  return [out, used];
}

// `truncate_chars_stating`: half the room from the head and half from the
// tail, each on a UTF-8 boundary, the banner on its own line between.
function capChars(text, cap) {
  const bytes = encoder.encode(text);
  const total = bytes.length;
  const newlines = (from, to) => bytes.subarray(from, to).reduce((n, b) => n + (b === 10 ? 1 : 0), 0);
  const isBoundary = (i) => i <= 0 || i >= total || (bytes[i] & 0xc0) !== 0x80;
  const available = Math.max(0, cap - (byteLength(banner(total, newlines(0, total))) + 2));
  let headEnd = Math.floor(available / 2);
  while (!isBoundary(headEnd)) headEnd -= 1;
  let tailStart = total - (available - headEnd);
  while (!isBoundary(tailStart)) tailStart += 1;
  const headMidLine = headEnd > 0 && bytes[headEnd - 1] !== 10;
  const dropped = Math.max(0, newlines(headEnd, tailStart) - (headMidLine ? 1 : 0));
  const decoder = new TextDecoder();
  const head = decoder.decode(bytes.subarray(0, headEnd));
  const gap = head === "" || head.endsWith("\n") ? "" : "\n";
  return `${head}${gap}${banner(total, dropped)}\n${decoder.decode(bytes.subarray(tailStart))}`;
}

// `text` whole when it fits `cap` UTF-8 bytes, else its head and tail
// around the server's own banner: a port of `truncate::truncate_middle`,
// whole lines first and a byte cut only where it would cut one, so the
// server's `cap_output` finds the card under its cap and never cuts it
// again.
export function capMiddle(text, cap) {
  const total = byteLength(text);
  if (total <= cap) return text;
  const lines = rustLines(text);
  // Room set once for the widest count this text can drop, as the Rust
  // code does, so the banner this split states always fits.
  const available = Math.max(0, cap - (byteLength(banner(total, lines.length)) + 2));
  let [head, headUsed] = takeLines(lines, Math.floor(available / 2), false);
  const [tail, tailUsed] = takeLines(lines, available - headUsed, true);
  if (headUsed + tailUsed < available) {
    const [head2, used2] = takeLines(lines, available - tailUsed, false);
    if (used2 > headUsed) [head, headUsed] = [head2, used2];
  }
  const dropped = Math.max(0, lines.length - (head.length + tail.length));
  if (dropped === 0 || head.length === 0 || tail.length === 0 || headUsed + tailUsed < Math.floor(available / 2)) {
    return capChars(text, cap);
  }
  return `${head.join("\n")}\n${banner(total, dropped)}\n${tail.join("\n")}`;
}

// The command and output a card carries, cut so the body fits the
// server's body cap whatever the text (`tui_routes::fit_card`).
export function fitCard(command, output) {
  let commandCap = 8 * 1024;
  let outputCap = OUTPUT_CAP;
  for (;;) {
    const c = capMiddle(command, commandCap);
    const o = capMiddle(output, outputCap);
    const body = JSON.stringify({ command: c, output: o, exit_code: 0, interrupted: false });
    if (new TextEncoder().encode(body).length <= BODY_ROOM || outputCap < 256) return [c, o];
    commandCap = Math.floor(commandCap / 2);
    outputCap = Math.floor(outputCap / 2);
  }
}

// The session's terminal over `api.js`'s terminal routes: `{shell,
// listen(fn), write(text), close()}`, `fn` called with each chunk of text
// and with null once the terminal is gone.
async function terminalPty(api, sessionId) {
  const opened = await api.terminalOpen(sessionId);
  const decoder = new TextDecoder();
  let listener = () => {};
  let stopEvents = () => {};
  stopEvents = api.openTerminalEvents(opened.id, (e) => {
    if (e.type === "output") listener(decoder.decode(b64decode(e.data?.data ?? ""), { stream: true }));
    else listener(null);
  });
  return {
    shell: opened.shell,
    listen(fn) {
      listener = fn;
    },
    write: (text) => api.terminalInput(opened.id, b64encode(text)),
    close() {
      stopEvents();
      api.terminalClose(opened.id).catch(() => {});
    },
  };
}

// The `!` lines of every session, one running at a time. `api` is
// `api.js` (its `shell` and terminal routes); `openPty(sessionId)` stands in
// for the terminal in a test; `onChange(running)` hears a line start
// (`{sessionId, command}`) and end (null).
export class ShellLines {
  constructor({ api, openPty = null, onChange = () => {} }) {
    this.api = api;
    this.openPty = openPty ?? ((sessionId) => terminalPty(api, sessionId));
    this.onChange = onChange;
    this.ptys = new Map();
    this.running = null;
    this.cancel = null;
  }

  // Runs `command` and logs its card; resolves true once the card is
  // posted. A failure rejects with it and closes the terminal, as the
  // terminal client does; one after the command ran (a refused post) is
  // marked `ran`, so the composer never offers the line to run twice.
  async run(sessionId, command) {
    if (!sessionId) throw new Error("Open a session to run a ! line");
    if (this.running) throw new Error("A ! line is still running; Esc stops it");
    this.running = { sessionId, command };
    this.onChange(this.running);
    let ran = false;
    try {
      const outcome = await this.runIn(sessionId, command);
      ran = true;
      const [c, o] = fitCard(command, outcome.output);
      await this.api.shell(sessionId, { command: c, output: o, exit_code: outcome.exitCode, interrupted: outcome.interrupted });
      return true;
    } catch (err) {
      this.forget(sessionId);
      if (!ran) throw err;
      const reason = err?.reason ?? err?.message ?? String(err);
      throw Object.assign(new Error(`The command ran but its card was not logged: ${reason}`), { ran: true });
    } finally {
      this.running = null;
      this.cancel = null;
      this.onChange(null);
    }
  }

  // Stops the running line: its terminal is closed and what it printed
  // kept, logged as interrupted.
  stop() {
    if (!this.cancel) return false;
    this.cancel();
    return true;
  }

  // Forgets a session's terminal (the session was deleted).
  forget(sessionId) {
    this.ptys.get(sessionId)?.close();
    this.ptys.delete(sessionId);
  }

  async runIn(sessionId, command) {
    let pty = this.ptys.get(sessionId);
    const fresh = !pty;
    if (fresh) {
      pty = await this.openPty(sessionId);
      this.ptys.set(sessionId, pty);
    }
    const family = familyOf(pty.shell);
    const nonce = freshNonce();
    const endMark = `${MARK}END-${nonce}:`;
    return new Promise((resolve, reject) => {
      let head = "";
      let tail = "";
      let dropped = false;
      let endTimer = null;
      let done = false;
      const text = () => `${head}${dropped ? "\n… output not kept …\n" : ""}${tail}`;
      const finish = (outcome) => {
        if (done) return;
        done = true;
        clearTimeout(endTimer);
        // Between lines the terminal is only answered, and one that closes
        // (its shell exited, the session was deleted) is forgotten, so the
        // next line opens a fresh one.
        pty.listen((chunk) => {
          if (chunk == null && this.ptys.get(sessionId) === pty) this.ptys.delete(sessionId);
          if (chunk?.includes("\u001b[6n")) pty.write("\u001b[1;1R").catch(() => {});
        });
        if (outcome.closed) {
          if (this.ptys.get(sessionId) === pty) this.ptys.delete(sessionId);
          pty.close();
        }
        resolve(outcome);
      };
      const read = () => readMarkers(strip(text()), nonce);
      this.cancel = () => {
        const got = read();
        finish({ output: got.output, exitCode: null, interrupted: true, closed: true });
      };
      const onChunk = (chunk) => {
        if (done) return;
        if (chunk == null) {
          const got = read();
          finish({ output: got.output, exitCode: got.ended ?? null, interrupted: false, closed: true });
          return;
        }
        // A cursor position ask (ConPTY and PSReadLine wait on it) is
        // answered as a terminal would.
        if (chunk.includes("\u001b[6n")) pty.write("\u001b[1;1R").catch(() => {});
        if (head.length < HEAD_KEEP) head += chunk;
        else {
          tail += chunk;
          if (tail.length > TAIL_KEEP) {
            tail = tail.slice(tail.length - TAIL_KEEP);
            dropped = true;
          }
        }
        const recent = tail || head;
        if (!strip(recent.slice(-8192)).includes(endMark)) return;
        const got = read();
        if (typeof got.ended === "number") {
          finish({ output: got.output, exitCode: got.ended, interrupted: false, closed: false });
        } else if (!endTimer) {
          // The end marker's code and line break may come a chunk later.
          endTimer = setTimeout(() => {
            const late = read();
            finish({ output: late.output, exitCode: late.ended ?? null, interrupted: false, closed: false });
          }, END_GRACE_MS);
        }
      };
      (async () => {
        // On Windows a fresh terminal silent for its first second is
        // answered once anyway: its cursor ask may have gone out before
        // this client was listening. What it printed meanwhile is no line's.
        if (fresh && /\.exe$/i.test(pty.shell ?? "")) await quietAnswer(pty, () => done);
        if (done) return;
        pty.listen(onChunk);
        if (fresh) {
          const first = setup(family);
          if (first) await pty.write(first);
        }
        if (!done) await pty.write(script(family, command, nonce));
      })().catch((err) => {
        if (done) return;
        done = true;
        this.forget(sessionId);
        reject(err);
      });
    });
  }
}

// Waits a second; a terminal that printed nothing meanwhile is sent the
// cursor position answer it may be waiting on.
function quietAnswer(pty, stopped) {
  return new Promise((resolve) => {
    let quiet = true;
    pty.listen((chunk) => {
      if (chunk != null) quiet = false;
      if (chunk?.includes("\u001b[6n")) pty.write("\u001b[1;1R").catch(() => {});
    });
    setTimeout(() => {
      if (quiet && !stopped()) pty.write("\u001b[1;1R").catch(() => {});
      resolve();
    }, 1000);
  });
}

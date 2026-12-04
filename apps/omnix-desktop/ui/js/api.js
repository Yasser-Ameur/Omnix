// The one place the UI reaches the server from: through the Tauri commands
// (`commands.rs`) when running inside the app, or directly over HTTP against
// `omnix serve` in dev mode, when this page is opened through a plain local
// HTTP server with `?port=&token=` in the URL (docs/omnix-desktop.md). Every
// other module calls these functions and never touches `fetch` or
// `window.__TAURI__` itself. A paired phone (`pair.js`) is dev mode against
// the page's own origin, `omnix serve`'s remote listener, with its phone token
// from `localStorage` in the `Authorization` header, never in a URL.

import { forgetPhone, noteList, noteRow, phone } from "./pair.js";

export { unpaired } from "./pair.js";

const params = new URLSearchParams(location.search);
const devPort = params.get("port");
const isTauri = typeof window.__TAURI__ !== "undefined";
const paired = phone();
const devToken = devPort ? params.get("token") : (paired?.token ?? null);
export const isPhone = !!paired;

// The per run key (`src/desk.rs`'s `Gate`): this
// module runs before any plugin bundle (app.js imports it first and loads
// bundles at boot), so it captures Tauri's own `invoke` and `listen` here
// and asks once for the key the commands that write a key, a trust, the
// settings file or a terminal's input, or quit, demand. No plugin bundle
// runs in this page: `plugins.js` loads each one only in a sandboxed frame
// with no `__TAURI__` and no reach to this page's `fetch`, talking to the
// app through its postMessage bridge alone (`docs/omnix-desktop.md`'s "Plugin
// bundles and the app's commands").
const tauriInvoke = isTauri ? window.__TAURI__.core.invoke.bind(window.__TAURI__.core) : null;
const tauriEvent = isTauri ? window.__TAURI__.event : null;
const tauriListen = tauriEvent ? tauriEvent.listen.bind(tauriEvent) : null;
const appKey = isTauri ? tauriInvoke("app_key") : Promise.resolve(null);
const devBase = devPort ? `http://127.0.0.1:${devPort}` : paired ? location.origin : null;

function assertConnected() {
  if (!isTauri && !devBase) {
    throw new Error(
      "no connection: open this page from the app, pair this phone, or add ?port=&token= for dev",
    );
  }
}

async function devJson(method, path, body) {
  const resp = await fetch(`${devBase}${path}`, {
    method,
    headers: {
      Authorization: `Bearer ${devToken}`,
      ...(body ? { "Content-Type": "application/json" } : {}),
    },
    body: body ? JSON.stringify(body) : undefined,
  });
  const text = await resp.text();
  // A phone whose pairing was revoked or expired pairs again.
  if (resp.status === 401 && isPhone) forgetPhone();
  if (!resp.ok) {
    throw httpError(resp.status, text, `${method} ${path}: ${resp.status} ${text}`);
  }
  return text ? JSON.parse(text) : null;
}

// A failed call as an Error carrying its HTTP `status` and `reason`, the
// server's own `{error}` sentence, so a caller matches on the status and
// shows the sentence, never the raw body. `refused` is the machine reason
// a delete's 409 names (`busy` or `undo`), null elsewhere.
function httpError(status, body, message) {
  const err = new Error(message);
  err.status = status;
  try {
    const parsed = JSON.parse(body);
    err.reason = parsed.error ?? null;
    err.refused = parsed.refused ?? null;
    // A failed launch's log (`launchStart`), null elsewhere.
    err.log = parsed.log ?? null;
  } catch {
    err.reason = null;
    err.refused = null;
  }
  err.reason ??= `the server answered ${status}`;
  return err;
}

// A Tauri command's failure is `client.rs`'s `expect_ok` text, which always
// starts `server returned status <code> <reason>: <body>` for an HTTP
// answer; anything else (no connection) stays a plain Error.
async function invokeHttp(command, args) {
  try {
    return await invoke(command, args);
  } catch (e) {
    const text = String(e);
    const m = /^server returned status (\d{3})[^:]*: ([\s\S]*)$/.exec(text);
    throw m ? httpError(Number(m[1]), m[2], text) : new Error(text);
  }
}

async function invoke(command, args) {
  return tauriInvoke(command, args);
}

// A fenced command: the call carries the key only this module holds.
async function invokeFenced(command, args = {}) {
  const key = await appKey;
  if (!key) throw new Error(`${command}: this window holds no app key`);
  return invokeHttp(command, { ...args, appKey: key });
}

export async function sessions() {
  assertConnected();
  return isTauri ? invoke("sessions") : devJson("GET", "/sessions");
}

export async function session(id) {
  assertConnected();
  return isTauri ? invoke("session", { id }) : devJson("GET", `/sessions/${id}`);
}

// The paged log, `GET /sessions/{id}/log?after=&limit=`:
// `{items, more}`, each item `{item, data, seq}`, never the header.
export async function sessionLog(id, after = 0, limit = LOG_PAGE) {
  assertConnected();
  return isTauri
    ? invokeHttp("session_log", { id, after, limit })
    : devJson("GET", `/sessions/${id}/log?after=${after}&limit=${limit}`);
}

// How many items one read of the paged log asks for: the route's own
// default page, so a log of 500 items or fewer opens in one read and a
// longer one in several.
export const LOG_PAGE = 500;

// The log items above `after` and up to `upto` (to the end without one),
// read a page at a time. A session opens through this rather than the
// whole log twice (`GET /sessions/{id}` then a full replay on the stream);
// a `stream.lagged` gap is read the same way.
export async function readLog(id, after = 0, upto = null) {
  const out = [];
  let cursor = after;
  for (;;) {
    const page = await sessionLog(id, cursor);
    const before = cursor;
    for (const item of page.items ?? []) {
      const seq = item.seq ?? cursor + 1;
      if (upto != null && seq > upto) return out;
      cursor = seq;
      out.push(item);
    }
    if (!page.more || cursor === before || (upto != null && cursor >= upto)) return out;
  }
}

// `POST /sessions/{id}/compact`: `{compacted}`; a 409 (a turn
// runs) rejects with the server's reason.
export async function compactSession(id) {
  assertConnected();
  return isTauri
    ? invokeHttp("compact_session", { id })
    : devJson("POST", `/sessions/${id}/compact`, {});
}

// `POST /sessions/{id}/sandbox`: `{id, sandbox}`; a bad
// mode rejects with the server's reason.
export async function setSandbox(id, mode) {
  assertConnected();
  return isTauri
    ? invokeHttp("set_sandbox", { id, mode })
    : devJson("POST", `/sessions/${id}/sandbox`, { mode });
}

export async function createSession(capability, cwd, worktree = false) {
  assertConnected();
  // A session in a git worktree of its own goes
  // through the fenced settings command, which carries the field.
  if (worktree) {
    return settingsRequest("POST", "/sessions", { capability, cwd, worktree: true }).then((v) => v.id);
  }
  return isTauri
    ? invoke("create_session", { capability, cwd })
    : devJson("POST", "/sessions", { capability, cwd }).then((v) => v.id);
}

// `model`/`effort` are the composer's picker choice,
// optional so a caller with no route sends a plain turn; the Tauri
// `send_turn` command carries both to `POST /sessions/{id}/turns`.
// `attachments` is the composer strip's
// `[{name, mime, data}]`, left off the body when empty. `mode` is the
// composer's mode chip's own pick, the exact same optional-field pattern as
// `model`/`effort`: left undefined when the user has never opened the picker
// for this session, so the field is simply missing from the body rather than
// sent as `null`, and a server that does not read it just never sees it.
export async function sendTurn(id, text, model, effort, attachments, mode, provider) {
  assertConnected();
  const list = attachments && attachments.length ? attachments : null;
  // The provider the model was picked under, so the server
  // never runs a plan pick on an API key that offers the same id.
  provider = model ? (provider ?? undefined) : undefined;
  return isTauri
    ? invoke("send_turn", { id, text, model, provider, effort, mode, attachments: list })
    : devJson("POST", `/sessions/${id}/turns`, { text, model, provider, effort, mode, attachments: list ?? undefined });
}

// The composer's plus button in the app: the shell's own multi select file
// dialog (`commands::pick_files`), each picked file read Rust side into
// `{name, mime, bytes, data}`. Dev mode has no native dialog; the composer
// opens its own `<input type=file multiple>` instead.
export async function pickFiles() {
  if (!isTauri) return null;
  return invoke("pick_files");
}

// A stored attachment as a URL an `<img>` can show: `GET /sessions/{id}/
// attachments/{file}` needs the bearer token, which an `<img src>` cannot
// send, so the bytes are fetched here and handed back as a blob URL (dev)
// or a data URL (the app's `attachment` command). Cached per file, since a
// replay draws the same thumbnail again.
const attachmentUrls = new Map();

export function attachmentUrl(id, file) {
  const key = `${id}/${file}`;
  if (!attachmentUrls.has(key)) {
    attachmentUrls.set(key, fetchAttachmentUrl(id, file));
  }
  return attachmentUrls.get(key);
}

async function fetchAttachmentUrl(id, file) {
  assertConnected();
  if (isTauri) {
    const found = await invoke("attachment", { id, file });
    return `data:${found.mime};base64,${found.data}`;
  }
  const resp = await fetch(`${devBase}/sessions/${id}/attachments/${encodeURIComponent(file)}`, {
    headers: { Authorization: `Bearer ${devToken}` },
  });
  if (!resp.ok) throw new Error(`attachment ${file}: ${resp.status}`);
  return URL.createObjectURL(await resp.blob());
}

// `note`: what the person told the model with a denial, or
// null; the server keeps it on the `decision` item and in the call's result.
export async function decide(id, turn, toolCallId, allow, remember, note = null) {
  assertConnected();
  return isTauri
    ? invoke("decide", { id, turn, toolCallId, allow, remember, note })
    : devJson("POST", `/sessions/${id}/decisions`, {
        turn,
        tool_call_id: toolCallId,
        allow,
        remember,
        ...(note ? { note } : {}),
      });
}

// `POST /sessions/{id}/rename` answers `{id, title}` with
// the title as the server stored it (trimmed); `DELETE /sessions/{id}`
// answers `{deleted: [ids]}`, the session and every child agent under it,
// or a 409 while a turn runs unless `force`.
export async function renameSession(id, title) {
  assertConnected();
  return isTauri
    ? invokeHttp("rename_session", { id, title })
    : devJson("POST", `/sessions/${id}/rename`, { title });
}

// `POST /sessions/{id}/fork` answers `{id}`, a new session
// holding the log up to and including `atItem`, or all of it without one.
export async function forkSession(id, atItem = null) {
  assertConnected();
  return isTauri
    ? invokeHttp("fork_session", { id, atItem })
    : devJson("POST", `/sessions/${id}/fork`, atItem == null ? {} : { at_item: atItem });
}

// `POST /sessions/{id}/turns/{turn}/undo` (or `/redo`) answers
// `{files}`, the files written back; a refusal rejects with the server's
// own `reason` (a file changed since, the turn already undone).
export async function undoTurn(id, turn, redo = false) {
  assertConnected();
  return isTauri
    ? invokeHttp("undo_turn", { id, turn, redo })
    : devJson("POST", `/sessions/${id}/turns/${turn}/${redo ? "redo" : "undo"}`, {});
}

export async function deleteSession(id, force = false, discard = false) {
  assertConnected();
  // `?discard=1` also removes the session's
  // worktree and branch, through the fenced settings command.
  if (discard) {
    const query = force ? "?force=1&discard=1" : "?discard=1";
    return settingsRequest("DELETE", `/sessions/${id}${query}`);
  }
  return isTauri
    ? invokeHttp("delete_session", { id, force })
    : devJson("DELETE", `/sessions/${id}${force ? "?force=1" : ""}`);
}

// --- Worktrees, goals and loops (docs/omnix.md 4.19) ---

/// `POST /sessions/{id}/worktree/apply`: `{mode, base, branch, commit,
/// files}`, or an Error carrying the 409's `reason` and `refused`.
export function applyWorktree(id, mode) {
  return settingsRequest("POST", `/sessions/${id}/worktree/apply`, mode ? { mode } : {});
}

/// `POST /sessions/{id}/goal`: `{goal}`.
export function setGoal(id, text) {
  return settingsRequest("POST", `/sessions/${id}/goal`, { text });
}

/// `DELETE /sessions/{id}/goal`: `{goal}`.
export function stopGoal(id) {
  return settingsRequest("DELETE", `/sessions/${id}/goal`);
}

/// `POST /sessions/{id}/loops`: `{loop}`.
export function addLoop(id, intervalSecs, prompt) {
  return settingsRequest("POST", `/sessions/${id}/loops`, { interval_secs: intervalSecs, prompt });
}

/// `GET /sessions/{id}/loops`: `{loops}`.
export function listLoops(id) {
  return settingsRequest("GET", `/sessions/${id}/loops`);
}

/// `DELETE /sessions/{id}/loops/{loop}`.
export function deleteLoop(id, loopId) {
  return settingsRequest("DELETE", `/sessions/${id}/loops/${encodeURIComponent(loopId)}`);
}

/// `POST /sessions/{id}/best-of`: `{runs}`.
export function bestOf(id, n) {
  return settingsRequest("POST", `/sessions/${id}/best-of`, n ? { n } : {});
}

export async function abort(id) {
  assertConnected();
  return isTauri ? invoke("abort", { id }) : devJson("POST", `/sessions/${id}/abort`);
}

// A message for the running turn (`POST /sessions/{id}/steer`),
// taken at its next model step boundary; rejects naming status 409 when no
// turn runs or `expectedTurn` names another one.
export async function steer(id, text, expectedTurn, effort) {
  assertConnected();
  return isTauri
    ? invoke("steer", { id, text, expectedTurn, effort })
    : devJson("POST", `/sessions/${id}/steer`, { text, expected_turn: expectedTurn, effort });
}

// A `!` line's card (`POST /sessions/{id}/shell`,
// `tui_routes::shell`), `{command, output, exit_code, interrupted}`. The
// server runs nothing: `shell.js` ran the line in the session's terminal,
// and this logs the one `shell` item the transcript draws.
export async function shell(id, card) {
  assertConnected();
  return isTauri ? invokeHttp("post_shell", { id, card }) : devJson("POST", `/sessions/${id}/shell`, card);
}

export async function routes() {
  assertConnected();
  return isTauri ? invoke("routes") : devJson("GET", "/routes");
}

// Plugins (docs/omnix.md 4.17): any route under `/plugins`,
// through the app's `plugin_request` command, which refuses every other
// path, or straight over HTTP in dev mode.
export async function pluginRequest(method, path, body) {
  assertConnected();
  return isTauri
    ? invokeHttp("plugin_request", { method, path, body: body ?? null })
    : devJson(method, path, body);
}

// One file of a plugin's embedded bundle, as `{mime, text}` for a script or
// a style and `{mime, url}` for anything else, a blob URL the caller keeps
// (or revokes), since neither `<script src>` nor `<img src>` can send the
// bearer token itself.
export async function pluginAsset(id, file) {
  const { mime, bytes } = await pluginAssetBytes(id, file);
  if (isText(mime)) return { mime, text: new TextDecoder().decode(bytes) };
  return { mime, url: URL.createObjectURL(new Blob([bytes], { type: mime })) };
}

// A bundle file for a plugin frame, as `{mime,
// text}` for text and `{mime, bytes}` (an ArrayBuffer) for the rest, since
// a blob URL of this page is another origin's to the frame.
export async function pluginAssetData(id, file) {
  const { mime, bytes } = await pluginAssetBytes(id, file);
  if (isText(mime)) return { mime, text: new TextDecoder().decode(bytes) };
  return { mime, bytes: bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) };
}

function isText(mime) {
  return mime.startsWith("text/") || mime.includes("javascript");
}

async function pluginAssetBytes(id, file) {
  assertConnected();
  let mime;
  let bytes;
  if (isTauri) {
    const found = await invokeHttp("plugin_asset", { id, file });
    mime = found.mime;
    bytes = Uint8Array.from(atob(found.data), (c) => c.charCodeAt(0));
  } else {
    const resp = await fetch(`${devBase}/plugins/${id}/ui/${file}`, {
      headers: { Authorization: `Bearer ${devToken}` },
    });
    if (!resp.ok) throw new Error(`plugin asset ${id}/${file}: ${resp.status}`);
    mime = resp.headers.get("content-type") ?? "application/octet-stream";
    bytes = new Uint8Array(await resp.arrayBuffer());
  }
  return { mime, bytes };
}

// Reconnect, made resumable. `omnix serve` holds a session's stream open with
// a heartbeat, so a drop is the network's (a dropped wifi connection, a sleeping laptop);
// the fake server closes a quiet one after `IDLE_TIMEOUT` to stand in for
// it. Each log item's frame carries `id: <seq>`, and this reader keeps the
// newest one it handed on: the stream opens after `after` (the last `seq`
// the caller read from the paged log), every reconnect asks again for the
// items above the last `seq` drawn, and an item at or below it (an overlap)
// is dropped, so a drop neither loses nor repeats an item. The app's own
// reqwest stream sends that as `Last-Event-ID` (`events.rs`); the dev
// reader sends `?after=`, since the server's CORS preflight refuses a
// `Last-Event-ID` header from a page. A `stream.lagged {from, to}` (a
// reader too slow for the live broadcast) is answered by reading the gap
// from the paged log before anything after it is handed on. Reconnects
// back off 1s, 2s, 4s, capped at 30s, resetting once a frame arrives.
const RECONNECT_MIN_MS = 1000;
const RECONNECT_MAX_MS = 30000;

// One `omnix://event` listener for every session,
// handing each frame to its session's follower by a map lookup, where one
// listener per session ran every callback for every frame.
const tauriFollowers = new Map();
// Each start's number for the app's `Followers`: microseconds since the
// epoch, strictly rising, so a start never ranks below one before it, a
// reload's included, and one overtaken on the way starts nothing.
let lastToken = 0;
function startToken() {
  lastToken = Math.max(lastToken + 1, Math.floor((performance.timeOrigin + performance.now()) * 1000));
  return lastToken;
}

// Starts the app's follower for `id` and answers the token it runs under.
// A start the app ranks at or below the session's newest token starts
// nothing (`started: false`, with that token): when it is still this
// page's newest open for `id`, the page's clock stepped back across a
// reload, so it starts again above that token; otherwise a later open of
// this page overtook it, and its own token stops nothing.
async function startFollower(id, after, follower) {
  const token = startToken();
  const answer = await invoke("events", { id, after, token });
  if (answer?.started !== false) return answer?.token ?? token;
  if (tauriFollowers.get(id) !== follower) return token;
  lastToken = Math.max(lastToken, answer.token);
  const retry = startToken();
  const again = await invoke("events", { id, after, token: retry });
  return again?.started === false ? retry : again?.token ?? retry;
}
let tauriEvents = null;
function listenEvents() {
  tauriEvents ??= tauriListen("omnix://event", (e) => {
    tauriFollowers.get(e.payload.session)?.push(e.payload);
  });
  return tauriEvents;
}

// The live events held while a session opened, once its replay is drawn:
// each one the replay did not draw goes to
// `handle`, in arrival order; a `turn.done` the replay already drew goes to
// `ended`, since the turn still ended during the open and its live only
// side effect (a Stop's hand back) must run.
export function releaseHeld(events, after, handle, ended) {
  for (const event of events) {
    if (event.seq == null || event.seq > after) handle(event);
    else if (event.type === "turn.done") ended(event);
  }
}

// The per stream state both paths share: `last` the newest `seq` handed
// on, and a promise chain so a gap read finishes before the next frame.
// A failed gap read is tried again, 1 s doubling to 30 s, and nothing
// after the gap is handed on meanwhile: `last` never moves past an item
// that was not drawn. `stopped()` ends the retries once
// the stream is closed for good.
export function seqFollower(
  id,
  onEvent,
  after = 0,
  readGap = (from, to) => readLog(id, from, to),
  wait = sleep,
  stopped = () => false,
) {
  let last = after;
  let chain = Promise.resolve();
  const deliver = async ({ type, data, seq }) => {
    if (type === "stream.lagged") {
      const from = Math.min(Number(data?.from ?? last), last);
      const to = Number(data?.to ?? from);
      let items = null;
      for (let backoff = RECONNECT_MIN_MS; items == null; backoff = Math.min(backoff * 2, RECONNECT_MAX_MS)) {
        try {
          items = await readGap(from, to);
        } catch (err) {
          console.error(`could not read the gap ${from}..${to} of ${id}, retrying`, err);
          if (stopped()) return;
          await wait(backoff);
        }
      }
      for (const item of items) {
        if (item.seq == null || item.seq <= last) continue;
        last = item.seq;
        onEvent({ session: id, type: item.item, data: item.data ?? {}, seq: item.seq });
      }
      return;
    }
    if (seq != null) {
      if (seq <= last) return;
      last = seq;
    }
    onEvent({ session: id, type, data, seq: seq ?? null });
  };
  return {
    push(frame) {
      chain = chain.then(() => deliver(frame));
      return chain;
    },
    get last() {
      return last;
    },
  };
}

/// Subscribes `onEvent({session, type, data, seq})` to one session's stream
/// from after `after`. In the app this opens the `events` command, which
/// reconnects on its own with `Last-Event-ID`, and listens for the Tauri
/// event it forwards; in dev mode it reads the SSE response body directly,
/// reconnecting with `?after=`. `signal` ends a dev stream for good: app.js
/// closes each session's stream once it leaves the screen, since a browser
/// allows six connections per origin and one held per opened session
/// blocked every later fetch after a few forks.
export async function openEvents(id, onEvent, signal, after = 0) {
  assertConnected();
  const follower = seqFollower(id, onEvent, after, undefined, sleep, () => !!signal?.aborted);
  if (isTauri) {
    // One follower per session: opening a session again
    // supersedes the follower before it, and the app's `events` command
    // stops that session's earlier Rust follower, so no event arrives
    // twice.
    tauriFollowers.set(id, follower);
    await listenEvents();
    // Closed while the listener was set up (the first one's round trip at
    // boot): no follower is started at all.
    if (signal?.aborted) {
      if (tauriFollowers.get(id) === follower) tauriFollowers.delete(id);
      return;
    }
    // The stop names the token this start answered, and waits for it, so
    // it can never overtake its start or stop a later one (`Followers`).
    const started = startFollower(id, after, follower);
    signal?.addEventListener(
      "abort",
      () => {
        if (tauriFollowers.get(id) === follower) tauriFollowers.delete(id);
        started.then((token) => invoke("events_stop", { id, token })).catch(() => {});
      },
      { once: true },
    );
    try {
      await started;
    } catch (err) {
      // A failed start holds nothing: the next open starts again.
      if (tauriFollowers.get(id) === follower) tauriFollowers.delete(id);
      throw err;
    }
    return;
  }
  let backoff = RECONNECT_MIN_MS;
  for (;;) {
    let connected = false;
    try {
      const resp = await fetch(`${devBase}/sessions/${id}/events?after=${follower.last}`, {
        headers: { Authorization: `Bearer ${devToken}` },
        signal,
      });
      // A 404 is a session that is gone (deleted): nothing to reconnect to.
      if (resp.status === 404) return;
      if (!resp.ok || !resp.body) {
        throw new Error(`events ${resp.status}`);
      }
      const reader = resp.body.getReader();
      const decoder = new TextDecoder();
      let buffer = "";
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });
        let sep;
        while ((sep = buffer.indexOf("\n\n")) !== -1) {
          const frame = buffer.slice(0, sep);
          buffer = buffer.slice(sep + 2);
          const event = parseFrame(frame);
          if (!event) continue;
          // Any frame proves the server is back; the backoff resets here.
          connected = true;
          backoff = RECONNECT_MIN_MS;
          await follower.push(event);
        }
      }
    } catch (err) {
      if (signal?.aborted) return;
      console.error(`events stream for ${id} dropped, reconnecting`, err);
    }
    if (signal?.aborted) return;
    if (!connected) backoff = Math.min(backoff * 2, RECONNECT_MAX_MS);
    await sleep(backoff);
  }
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

// The server wide `GET /events` firehose: one
// `session.list` snapshot on connect, `session.changed` rows after (a
// create, a turn's start and end, a park, a decision, the first user item).
// The sidebar, the right column's Background tasks panel and the active
// session's own header title all read this instead of each doing its own
// `GET /sessions` refresh after every event of the session on screen: one
// connection here plus one per opened session (`openEvents`) stays under
// the browser's six-per-origin cap.
//
// `omnix-desktop` carries an `events_all` Tauri command (`commands.rs`,
// `events::spawn_all`) that opens this same route on its own thread and
// reconnects with the same backoff this dev-mode reader uses, so
// the built app's sidebar and Background tasks panel follow the firehose
// too: the boot time
// `GET /sessions` is the first paint, and the firehose keeps it current.
// `session.deleted` (`{id}`) reaches `onDeleted`, so a row
// deleted from another client leaves this one's sidebar too.
// `onMod(type, data)` takes the `mod.*` frames this desktop
// client is sent (`?surface=desktop`), never logged.
export async function openSessionsStream(onList, onChanged, onDeleted = () => {}, onMod = () => {}) {
  assertConnected();
  if (isTauri) {
    await tauriListen("omnix://sessions", (e) => {
      if (e.payload.type === "session.list") onList(e.payload.data);
      else if (e.payload.type === "session.changed") onChanged(e.payload.data);
      else if (e.payload.type === "session.deleted") onDeleted(e.payload.data);
      else if (String(e.payload.type).startsWith("mod.")) onMod(e.payload.type, e.payload.data);
    });
    await invoke("events_all");
    return;
  }
  let backoff = RECONNECT_MIN_MS;
  for (;;) {
    let connected = false;
    try {
      const resp = await fetch(`${devBase}/events?surface=desktop`, {
        headers: { Authorization: `Bearer ${devToken}` },
      });
      if (resp.status === 401 && isPhone) {
        forgetPhone();
        return;
      }
      if (!resp.ok || !resp.body) {
        throw new Error(`events ${resp.status}`);
      }
      const reader = resp.body.getReader();
      const decoder = new TextDecoder();
      let buffer = "";
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });
        let sep;
        while ((sep = buffer.indexOf("\n\n")) !== -1) {
          const frame = buffer.slice(0, sep);
          buffer = buffer.slice(sep + 2);
          const event = parseFrame(frame);
          if (!event) continue;
          connected = true;
          backoff = RECONNECT_MIN_MS;
          // A phone rings while open when a session starts waiting.
          if (isPhone && event.type === "session.list") noteList(event.data);
          if (isPhone && event.type === "session.changed") noteRow(event.data);
          if (event.type === "session.list") onList(event.data);
          else if (event.type === "session.changed") onChanged(event.data);
          else if (event.type === "session.deleted") onDeleted(event.data);
          else if (String(event.type).startsWith("mod.")) onMod(event.type, event.data);
        }
      }
    } catch (err) {
      console.error("the server events stream dropped, reconnecting", err);
    }
    if (!connected) backoff = Math.min(backoff * 2, RECONNECT_MAX_MS);
    await sleep(backoff);
  }
}

// One SSE frame: its `event:`, its `data:` parsed, and its `id:` (a log
// item's `seq`) as a number, null when it has none.
export function parseFrame(frame) {
  let type = "message";
  let seq = null;
  const dataLines = [];
  for (const line of frame.split("\n")) {
    if (line.startsWith("event:")) {
      type = line.slice(6).trim();
    } else if (line.startsWith("data:")) {
      dataLines.push(line.slice(5).trim());
    } else if (line.startsWith("id:")) {
      const n = Number(line.slice(3).trim());
      seq = Number.isInteger(n) ? n : null;
    }
  }
  if (dataLines.length === 0) return null;
  try {
    return { type, data: JSON.parse(dataLines.join("\n")), seq };
  } catch {
    return { type, data: dataLines.join("\n"), seq };
  }
}

/// The thread header's branch and worktree line: read on the Rust side
/// (`commands::git_info`) from the session's own cwd in the app. Dev mode has
/// no filesystem to read a real repo from either, but the harness still needs
/// the Claude desktop app's branch bar to show up, so it asks the fake server's own canned
/// `/git-info` route instead (`dev/fake_server.py`'s `CANNED_GIT_INFO`, a dev-only
/// stand-in for the same shape, the same pattern `launchConfig` below
/// already uses for `.claude/launch.json`).
export async function gitInfo(cwd) {
  if (!cwd) return null;
  if (isTauri) return invoke("git_info", { cwd });
  try {
    return await devJson("GET", `/git-info?cwd=${encodeURIComponent(cwd)}`);
  } catch {
    return null;
  }
}

/// The Servers panel's list (spec section 6): `<cwd>/.claude/launch.json`
/// read on the Rust side (`commands::launch_config`) since the
/// webview has no filesystem access. Dev mode has no such filesystem to read,
/// so it returns null and the caller falls back to the fake server's own canned list
/// (`dev/fake_server.py`'s `/launch-config` route, a dev-only
/// stand-in for the same shape).
export async function launchConfig(cwd) {
  if (isTauri) {
    if (!cwd) return [];
    return invoke("launch_config", { cwd });
  }
  if (!cwd) return null;
  try {
    return await devJson("GET", `/launch-config?cwd=${encodeURIComponent(cwd)}`);
  } catch {
    return null;
  }
}

// The sidebar footer's server version (spec section 2):
// `omnix-desktop` carries a `health` Tauri command (`commands.rs`) over
// `GET /health`, so the built app reads the version as dev mode does.
// Settings' Mascot section (spec section 7): the skin `pet.toml` picks,
// read Rust side (`commands::pet_skin`, the one place `pet.toml` is read).
// Dev mode has no such file to read either, so it returns null and the
// settings row says so rather than making up a skin.
export async function petSkin() {
  if (!isTauri) return null;
  return invoke("pet_skin");
}

// The app's own server status (Tauri only): connected, or why the server
// could not start. Dev mode has no sidecar, so it reports connected.
export async function serverStatus() {
  if (isTauri) return invoke("server_status");
  return { connected: true, error: null };
}

export async function retryServer() {
  if (isTauri) return invoke("retry_server");
}

// The supervisor's word on a server that exited on
// its own, `{error}` once it stopped restarting it, `{error: null}` once a
// restart answered. Dev mode has no supervisor.
// Help > Open logs folder: `<home>/logs` in the OS's file manager.
export async function openLogs() {
  if (isTauri) return invoke("open_logs").catch((err) => console.error("open logs", err));
}

export function onServerChange(handler) {
  if (isTauri) tauriListen("omnix://server", (e) => handler(e.payload ?? {}));
}

export async function health() {
  if (isTauri) return invoke("health");
  assertConnected();
  return devJson("GET", "/health");
}

// `GET /account`, `{providers: [{id, kind, plan?, logged_in}]}`.
// In the built app the command keeps a good answer for 5 s: a call within that
// returns it again, a later one waits for a fresh answer, errors included, so
// a sign in or out shows on the first call more than 5 s after the last answer.
export async function account() {
  if (isTauri) return invoke("account");
  assertConnected();
  return devJson("GET", "/account");
}

// `GET /sessions/{id}/wait?until=&timeout=` (docs/omnix.md 4.10): not called by
// any view, wired here so a caller does not have to duplicate the
// dev/Tauri split every other function in this module carries.
export async function waitSession(id, until, timeoutSecs) {
  assertConnected();
  if (isTauri) return invoke("wait_session", { id, until, timeout: timeoutSecs ?? null });
  const query = timeoutSecs ? `&timeout=${timeoutSecs}` : "";
  return devJson("GET", `/sessions/${id}/wait?until=${until}${query}`);
}

export function onFocusInput(handler) {
  if (isTauri) {
    tauriListen("omnix://focus-input", handler);
  }
}


// The browser pane and the Servers panel's Start control (docs/omnix.md
// 4.16): a real Tauri child webview per tab in the
// app (`commands.rs`'s `browser_*` commands, `src/browser.rs`), an iframe
// standing in for it in dev mode, since dev mode has no Tauri window to
// embed a child webview inside. `isTauriApp` lets `rightcol.js` pick which
// of the two it is drawing without duplicating the `window.__TAURI__` check
// this module already makes at the top.
export const isTauriApp = isTauri;

export async function browserOpen(url) {
  if (!isTauri) return null;
  return invoke("browser_open", { url });
}

export async function browserSelect(tab) {
  if (!isTauri) return null;
  return invoke("browser_select", { tab });
}

export async function browserNavigate(tab, url) {
  if (!isTauri) return null;
  return invoke("browser_navigate", { tab, url });
}

export async function browserBack() {
  if (!isTauri) return null;
  return invoke("browser_back", {});
}

export async function browserForward() {
  if (!isTauri) return null;
  return invoke("browser_forward", {});
}

export async function browserReload() {
  if (!isTauri) return null;
  return invoke("browser_reload", {});
}

export async function browserClose(tab) {
  if (!isTauri) return null;
  return invoke("browser_close", { tab });
}

export async function browserTabs() {
  if (!isTauri) return [];
  return invoke("browser_tabs", {});
}

export async function browserLayout(x, y, w, h) {
  if (!isTauri) return null;
  return invoke("browser_layout", { x, y, w, h });
}

// `launch_start` spawns the entry's command and waits for its port (Rust
// side, since the webview has no process or filesystem access); dev mode
// has no process to spawn either, so it asks the fake server's canned
// `/launch/start` stub for the url instead (`dev/fake_server.py`).
//
// A failure rejects with an Error whose `message` is the sentence for the
// row and whose `log` names the file the command already wrote to (null
// when nothing started): Tauri rejects with `{message, log}`
// (`commands::LaunchError`), the dev stub with an HTTP error body
// `{error, log}`.
export async function launchStart(name, cwd) {
  try {
    if (isTauri) return await invoke("launch_start", { name, cwd });
    return await devJson("POST", "/launch/start", { name, cwd });
  } catch (raw) {
    const err = new Error(raw?.reason ?? raw?.message ?? String(raw));
    err.log = raw?.log ?? null;
    throw err;
  }
}

export async function launchStop(name) {
  if (!isTauri) return null;
  return invoke("launch_stop", { name });
}

// The Servers row's "Open log": the OS opens the file `launch_start` named
// for the entry's output. Dev mode has no file to open.
export async function launchOpenLog(name) {
  if (!isTauri) return null;
  return invoke("launch_open_log", { name });
}

// File > Open folder and the sidebar's folder row: the app's own `pick_folder`
// command (the shell's folder dialog, no plugin), a `prompt()` for a
// path in dev mode, where no such picker exists. `null` on cancel either
// way, never an empty string.
// --- Terminal pane (docs/omnix.md 4.10) ---
//
// Same dev/Tauri split as every other function here. In the app the pty's
// output arrives as a `omnix://terminal` event (`{id, type, data}`,
// `apps/omnix-desktop/src/terminal.rs`), the same "spawn once, stream
// forever" shape `openEvents` already uses for a session's turn events; in
// dev mode this reads the SSE body directly, same framing, same base64
// wrapping.

/// `POST /sessions/{id}/terminals`: opens a pty for that session, `{id,
/// shell, cwd}`.
export async function terminalOpen(sessionId) {
  assertConnected();
  return isTauri
    ? invoke("terminal_open", { id: sessionId })
    : devJson("POST", `/sessions/${sessionId}/terminals`, {});
}

/// `data` is already base64 (the caller's own VT writer encodes it once, so
/// neither this function nor the server ever has to).
export async function terminalInput(terminalId, dataB64) {
  assertConnected();
  return isTauri
    ? invokeFenced("terminal_input", { id: terminalId, data: dataB64 })
    : devJson("POST", `/terminals/${terminalId}/input`, { data: dataB64 });
}

export async function terminalResize(terminalId, cols, rows) {
  assertConnected();
  return isTauri
    ? invoke("terminal_resize", { id: terminalId, cols, rows })
    : devJson("POST", `/terminals/${terminalId}/resize`, { cols, rows });
}

export async function terminalClose(terminalId) {
  assertConnected();
  return isTauri
    ? invoke("terminal_close", { id: terminalId })
    : devJson("POST", `/terminals/${terminalId}/close`, {});
}

/// Subscribes `onEvent({type, data})` to one terminal's output stream
/// (`type` is `"output"` with `{data: base64}`, or `"closed"`/`"error"`).
/// Returns a `stop()` function; unlike `openEvents` this does not
/// reconnect on its own; a stream that ends means the terminal is gone
/// (the shell exited, or `close` ran), and the caller (`terminal.js`) marks
/// that tab dead rather than growing an SSE connection forever behind a
/// closed tab.
export function openTerminalEvents(terminalId, onEvent) {
  let stopped = false;
  if (isTauri) {
    let unlisten = null;
    tauriListen("omnix://terminal", (e) => {
        if (!stopped && e.payload.id === terminalId) onEvent(e.payload);
      })
      .then((fn) => {
        if (stopped) fn();
        else unlisten = fn;
      });
    invoke("terminal_events", { id: terminalId }).catch((err) =>
      onEvent({ type: "error", data: { message: String(err) } }),
    );
    return () => {
      stopped = true;
      if (unlisten) unlisten();
    };
  }
  const controller = new AbortController();
  (async () => {
    try {
      const resp = await fetch(`${devBase}/terminals/${terminalId}/events`, {
        headers: { Authorization: `Bearer ${devToken}` },
        signal: controller.signal,
      });
      if (!resp.ok || !resp.body) throw new Error(`events ${resp.status}`);
      const reader = resp.body.getReader();
      const decoder = new TextDecoder();
      let buffer = "";
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });
        let sep;
        while ((sep = buffer.indexOf("\n\n")) !== -1) {
          const frame = buffer.slice(0, sep);
          buffer = buffer.slice(sep + 2);
          const event = parseFrame(frame);
          if (event) onEvent({ type: event.type, data: event.data });
        }
      }
    } catch (err) {
      if (!stopped) onEvent({ type: "error", data: { message: String(err) } });
    }
  })();
  return () => {
    stopped = true;
    controller.abort();
  };
}

export async function pickFolder() {
  if (isTauri) {
    const path = await invoke("pick_folder");
    return path || null;
  }
  const path = prompt("Path to open as a project folder?", "");
  return path && path.trim() ? path.trim() : null;
}

// --- Settings (docs/omnix.md 4.10's `GET /doctor` and the
// rest) ---
//
// The server routes the Settings page reads go through one command in the
// app, `settings_request`, which refuses any other route; in dev mode they
// go straight to the fake server.
async function settingsRequest(method, path, body) {
  assertConnected();
  return isTauri
    ? invokeFenced("settings_request", { method, path, body: body ?? null })
    : devJson(method, path, body);
}

// `{providers, dictation}`: each provider's key or CLI login and the
// dictation engine, no probe spent.
export function doctor() {
  return settingsRequest("GET", "/doctor");
}

// The idle compaction switch, `{idle}` (docs/omnix.md 4.10's
// `POST /settings/compact`).
export function setIdleCompaction(idle) {
  return settingsRequest("POST", "/settings/compact", { idle });
}

// `GET /presets`, `{presets: [{name, model, effort, capability}]}`.
export function presets() {
  return settingsRequest("GET", "/presets");
}

// The ten slots, each call answering `{slots: [{n,
// text, name}]}` (docs/omnix.md 4.10).
export function slots() {
  return settingsRequest("GET", "/slots");
}

export function setSlot(n, text) {
  return settingsRequest("PUT", `/slots/${n}`, { text });
}

export function clearSlot(n) {
  return settingsRequest("DELETE", `/slots/${n}`);
}

// One capped completion: `{provider, reachable}`.
export function probeProvider(provider) {
  return settingsRequest("POST", "/doctor/probe", { provider });
}

// Writes the key to the OS keyring through the server; the key goes in the
// body and nowhere else, never into a log line or the URL.
export function storeKey(provider, key) {
  return settingsRequest("POST", "/setup/key", { provider, key });
}

// Sign in (docs/omnix.md 4.10: `POST /login/{provider}` and the rows after
// it): a sign in to the `claude_code` or `codex` CLI, `{id, state}`.
export function startLogin(provider) {
  return settingsRequest("POST", `/login/${encodeURIComponent(provider)}`);
}

// `{state, url?, code?, message?}`: starting, waiting, done, failed or
// cancelled.
export function loginState(id) {
  return settingsRequest("GET", `/login/${encodeURIComponent(id)}`);
}

// A code the browser showed, to the waiting claude sign in's input; in the
// body only, never the URL.
export function sendLoginCode(id, code) {
  return settingsRequest("POST", `/login/${encodeURIComponent(id)}/code`, { code });
}

// The waiting claude sign in printed no link: run it under the terminal,
// which shows one (`{state}`).
export function loginTerminal(id) {
  return settingsRequest("POST", `/login/${encodeURIComponent(id)}/terminal`);
}

export function cancelLogin(id) {
  return settingsRequest("POST", `/login/${encodeURIComponent(id)}/cancel`);
}

// The CLI's own logout: `{provider, ok, message?}`.
export function logout(provider) {
  return settingsRequest("POST", `/logout/${encodeURIComponent(provider)}`);
}

// A `claude setup-token` token, in the body only, never the URL.
export function storeClaudeToken(token) {
  return settingsRequest("POST", "/login/claude_code/token", { token });
}

// `{engine, url?, download?, gpu?, model?}`, `omnix setup dictation`.
export function setupDictation(body) {
  return settingsRequest("POST", "/setup/dictation", body);
}

// Records `seconds` on the server's microphone and transcribes it:
// `{text, latency_secs}`.
export function dictationTest(seconds) {
  return settingsRequest("POST", "/dictation/test", { seconds });
}

// Each settings file for a session in `cwd`, its permissions and hooks.
export function settingsLevels(cwd) {
  return settingsRequest("GET", `/settings?cwd=${encodeURIComponent(cwd)}`);
}

// `{markdown}`, the desktop's own doc as the server was built with it.
export function docs() {
  return settingsRequest("GET", "/docs");
}

// Mods (docs/omnix.md 4.18), through the settings routes:
// `GET /mods`, enable or disable, reload, a mod's command and a press,
// an input or a select on its drawing.
export function modsList() {
  return settingsRequest("GET", "/mods");
}

export function modsToggle(name, enabled) {
  return settingsRequest("POST", `/mods/${encodeURIComponent(name)}/${enabled ? "enable" : "disable"}`, {});
}

export function modsReload(name) {
  return settingsRequest("POST", `/mods/${encodeURIComponent(name)}/reload`, {});
}

export function modCommand(session, name, args) {
  return settingsRequest("POST", `/sessions/${encodeURIComponent(session)}/command`, { name, args });
}

export function modEvent(name, kind, body) {
  return settingsRequest("POST", `/mods/${encodeURIComponent(name)}/ui/${kind}`, body);
}

// `{cwd, servers: [{name, scope, transport, state,
// reason?, tools}], errors}` for `cwd`, the server's own folder for none.
function mcpPath(suffix, cwd) {
  return cwd ? `/mcp${suffix}?cwd=${encodeURIComponent(cwd)}` : `/mcp${suffix}`;
}

export function mcpServers(cwd) {
  return settingsRequest("GET", mcpPath("", cwd));
}

// Connects a server again: its row.
export function mcpReconnect(name, cwd) {
  return settingsRequest("POST", mcpPath(`/${encodeURIComponent(name)}/reconnect`, cwd));
}

// Trusts the folder's project servers at their hash and starts them: the
// named server's row.
export function mcpApprove(name, cwd) {
  return settingsRequest("POST", mcpPath(`/${encodeURIComponent(name)}/approve`, cwd));
}

// The trust store, `{projects: {<root>: {hooks_hash, at}}}`.
export function trustStore() {
  return settingsRequest("GET", "/trust");
}

// Trusts a root's hooks at a hash, or with `trust` false revokes it.
export function setTrust(root, hooksHash, trust) {
  return settingsRequest("POST", "/trust", { root, hooks_hash: hooksHash, trust });
}

// Remote control (docs/omnix.md 4.10): `GET /remote`
// `{enabled, bind, port, plain, url, fingerprint, devices, pending, error}`.
export function remoteState() {
  return settingsRequest("GET", "/remote");
}

// Turns the phone listener on or off; the same shape back.
export function setRemote(enabled) {
  return settingsRequest("POST", "/remote", { enabled });
}

// A fresh single use code: `{code, url, fingerprint, expires_in}`.
export function startPairing() {
  return settingsRequest("POST", "/remote/pair/start");
}

// The desktop's answer to a phone that posted the code; `approve` the
// confirm card's checkbox.
export function confirmPair(id, allow, approve) {
  return settingsRequest("POST", `/remote/pair/${encodeURIComponent(id)}/confirm`, { allow, approve });
}

// `{revoked: [id]}`; the phone's open streams close at once.
export function revokeDevice(id) {
  return settingsRequest("DELETE", `/remote/devices/${encodeURIComponent(id)}`);
}

export function revokeAllDevices() {
  return settingsRequest("DELETE", "/remote/devices");
}

// The desktop's own settings file (`desktop.json`: the notification
// toggles, the push to talk shortcut): the app's commands, the fake
// server's dev stand-in otherwise.
export async function desktopSettings() {
  if (isTauri) return invoke("desktop_settings");
  assertConnected();
  return devJson("GET", "/dev/desktop-settings");
}

export async function setDesktopSettings(change) {
  if (isTauri) return invokeFenced("set_desktop_settings", change);
  assertConnected();
  return devJson("POST", "/dev/desktop-settings", change);
}

// Settings > General's close to tray and start at login, app only:
// `{close_to_tray?, start_at_login?}`.
export async function setAppLife(change) {
  return invokeFenced("set_app_life", change);
}

// Quit through the app's own shutdown, only from the person's own click or
// key (`event.isTrusted`, which a script's synthetic event never has): the
// click mints a single use nonce and quits with it and the key. The dev
// harness has no app to quit, so callers show Quit only where
// `isTauriApp` holds.
export async function quitApp(event) {
  if (!isTauri || !event?.isTrusted) return false;
  const nonce = await invokeFenced("quit_nonce");
  await invokeFenced("quit", { nonce });
  return true;
}

// Help > Check for updates (app only): `{version}`, null when current; a
// build with no key compiled in or no feed set rejects, saying which.
export async function checkUpdate() {
  if (!isTauri) throw new Error("Updates are checked in the app, not the dev harness.");
  return invokeHttp("check_update");
}

// --- Sessions: search, archive and pin, read state, the usage limit
// wait and usage attribution (docs/omnix.md 4.10). In the app they go
// through `settings_request`, whose route list (`src/desk.rs`) names them.

// `{hits: [{session, title, seq, kind, snippet, at}]}`, no model call.
// `project`, a session folder, narrows it to that folder's
// sessions (the route compares a cwd exactly).
export function searchSessions(q, limit = 50, project) {
  const scope = project ? `&project=${encodeURIComponent(project)}` : "";
  return settingsRequest("GET", `/search?q=${encodeURIComponent(q)}&limit=${limit}${scope}`);
}

// The archived rows `GET /sessions` leaves out of its default list.
export function archivedSessions() {
  return settingsRequest("GET", "/sessions?archived=true");
}

// `verb` is `archive`, `unarchive`, `pin` or `unpin`: `{id, archived, pinned}`.
export function setSessionFlag(id, verb) {
  return settingsRequest("POST", `/sessions/${encodeURIComponent(id)}/${verb}`, {});
}

// The session read up to `seq`, for every client: `{id, read, unread}`.
export function markRead(id, seq) {
  return settingsRequest("POST", `/sessions/${encodeURIComponent(id)}/read`, { seq });
}

// A turn waiting out a usage limit goes on at once: `{until}`, a 409 when
// it is not waiting.
export function continueWait(id) {
  return settingsRequest("POST", `/sessions/${encodeURIComponent(id)}/continue`, {});
}

// `{total, by_model, by_skill, by_agent, by_mcp_server}`.
export function sessionUsage(id) {
  return settingsRequest("GET", `/sessions/${encodeURIComponent(id)}/usage`);
}

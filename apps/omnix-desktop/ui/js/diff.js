// A client side line diff for a delegated
// `Edit`/`Write` tool call, no library. A small LCS over lines, the same
// shape `git diff` uses for a text file: unchanged lines keep a leading
// space, an added line leads with "+", a removed line with "-". This text
// feeds straight into the diff renders (`renderInlineDiff` below, and
// `diff-pane.js`'s own), which tell "+"/"-" apart from a context line.

// Longest common subsequence over two line arrays, backtracked into an
// ordered list of {type: "context"|"add"|"del", line} ops. O(n*m) time and
// space, fine for a single file edit's line counts, not meant for a whole
// repository diff.
export function diffLines(oldLines, newLines) {
  const m = oldLines.length;
  const n = newLines.length;
  const dp = Array.from({ length: m + 1 }, () => new Array(n + 1).fill(0));
  for (let i = m - 1; i >= 0; i--) {
    for (let j = n - 1; j >= 0; j--) {
      dp[i][j] =
        oldLines[i] === newLines[j] ? dp[i + 1][j + 1] + 1 : Math.max(dp[i + 1][j], dp[i][j + 1]);
    }
  }
  const ops = [];
  let i = 0;
  let j = 0;
  while (i < m && j < n) {
    if (oldLines[i] === newLines[j]) {
      ops.push({ type: "context", line: oldLines[i] });
      i += 1;
      j += 1;
    } else if (dp[i + 1][j] >= dp[i][j + 1]) {
      ops.push({ type: "del", line: oldLines[i] });
      i += 1;
    } else {
      ops.push({ type: "add", line: newLines[j] });
      j += 1;
    }
  }
  while (i < m) {
    ops.push({ type: "del", line: oldLines[i] });
    i += 1;
  }
  while (j < n) {
    ops.push({ type: "add", line: newLines[j] });
    j += 1;
  }
  return ops;
}

// Splits on "\n" the way a tool's own string fields hold multi line text;
// an empty string is zero lines, not one empty line, so a `Write` with no
// prior content and empty new content counts nothing rather than one
// phantom line of each kind.
function toLines(text) {
  if (text === "" || text == null) return [];
  return String(text).split("\n");
}

// Builds the unified-style diff text a "files changed" row's `diff` field
// carries, plus its added/removed counts, from an old and a new string. A
// `Write` with no prior content (`oldText` omitted or null) counts every
// line of `newText` as added: this client never holds the
// file's previous contents, only what the tool call itself carried.
export function unifiedDiff(oldText, newText) {
  const oldLines = oldText == null ? [] : toLines(oldText);
  const newLines = toLines(newText);
  const ops = diffLines(oldLines, newLines);
  let added = 0;
  let removed = 0;
  const lines = ops.map((op) => {
    if (op.type === "add") {
      added += 1;
      return `+${op.line}`;
    }
    if (op.type === "del") {
      removed += 1;
      return `-${op.line}`;
    }
    return ` ${op.line}`;
  });
  return { diff: lines.join("\n"), added, removed };
}

// A client side reader for Codex's own `apply_patch` format
// (crates/omnix/src/tools/apply_patch.rs's doc comment): `*** Begin Patch`,
// one `*** Add File:`/`*** Update File:`/`*** Delete File:` section per
// file, `@@` hunk markers are context labels dropped here exactly as the
// Rust parser drops them, body lines are ` ` context, `-` removed or `+`
// added, `*** End Patch` closes it. An Add section's own body lines already
// carry the leading `+` verbatim (falling back to adding one, the same
// leniency the Rust parser's `strip_prefix('+').unwrap_or(...)` shows); an
// Update section's body already carries ` `/`-`/`+`, so joining it back
// with "\n" (`@@` lines dropped) is a diff `parseUnifiedDiff` above reads
// directly: no client side LCS needed, the patch already says what
// changed. A Delete section names a path but carries no body to diff.
// Lives here, not transcript.js, so it stays a plain data function this
// module's own test (`dev/diff_test.mjs`) can import without transcript.js's
// DOM/Tauri dependencies.
export function parseApplyPatchSections(patch) {
  const lines = String(patch).split("\n");
  const sections = [];
  let i = 0;
  while (i < lines.length && lines[i].trim() !== "*** Begin Patch") i += 1;
  i += 1;
  while (i < lines.length && lines[i].trim() !== "*** End Patch") {
    const line = lines[i];
    if (line.startsWith("*** Add File: ")) {
      const path = line.slice("*** Add File: ".length).trim();
      i += 1;
      const body = [];
      while (i < lines.length && !lines[i].startsWith("*** ")) {
        const l = lines[i];
        body.push(l.startsWith("+") ? l : `+${l}`);
        i += 1;
      }
      // An empty body line is a blank line of the file, as the server
      // writes it (`apply_patch.rs` keeps an unprefixed line whole); only a
      // last empty one is the file's closing line feed, no line of its own.
      if (body.at(-1) === "+") body.pop();
      sections.push({ path, kind: "add", diff: body.join("\n"), added: body.length, removed: 0 });
    } else if (line.startsWith("*** Update File: ")) {
      const path = line.slice("*** Update File: ".length).trim();
      i += 1;
      // Codex's rename, a `*** Move to:` line right under the
      // header; `movePath` is where the file lives once the patch applied.
      let movePath = null;
      if (i < lines.length && lines[i].startsWith("*** Move to: ")) {
        movePath = lines[i].slice("*** Move to: ".length).trim();
        i += 1;
      }
      const body = [];
      let added = 0;
      let removed = 0;
      while (i < lines.length && !lines[i].startsWith("*** ")) {
        const l = lines[i];
        if (!l.startsWith("@@")) {
          body.push(l);
          if (l.startsWith("+")) added += 1;
          else if (l.startsWith("-")) removed += 1;
        }
        i += 1;
      }
      const section = { path, kind: "update", diff: body.join("\n"), added, removed };
      if (movePath) section.movePath = movePath;
      sections.push(section);
    } else if (line.startsWith("*** Delete File: ")) {
      const path = line.slice("*** Delete File: ".length).trim();
      i += 1;
      sections.push({ path, kind: "delete", diff: "", added: 0, removed: 0 });
    } else {
      i += 1;
    }
  }
  return sections;
}

// A Codex patch as files changed rows (`{path, relPath, diff, added,
// removed, kind}`), relative to `cwd`. A renamed file's row is
// keyed by where it lives now and reads `old → new`, as Codex's diff
// summary shows a move; `from` keeps its source, so an earlier edit of that
// source folds into it (`mergeRowsByPath`), `was` its display path and
// `now` the new one.
export function patchFileRows(patch, cwd) {
  return parseApplyPatchSections(patch).map((section) => ({
    path: section.movePath ?? section.path,
    ...(section.movePath
      ? { from: section.path, was: relativePath(cwd, section.path), now: relativePath(cwd, section.movePath) }
      : {}),
    relPath: section.movePath
      ? `${relativePath(cwd, section.path)} → ${relativePath(cwd, section.movePath)}`
      : relativePath(cwd, section.path),
    diff: section.diff,
    added: section.added,
    removed: section.removed,
    kind: section.kind,
    // A deleted file's lines are not in the patch: nothing counted them
    // until the result reports them (`apply_patch`'s `deleted`).
    ...(section.kind === "delete" ? { uncounted: true } : {}),
  }));
}

// A Codex `file_change` item's `changes` as files changed rows,
// the codex route's own edits. `codex exec --json` names each change
// `{path, kind}`, `kind` a word (`add`, `delete`, `update`); the app
// server's item spells `kind` `{type, move_path}` and adds a `diff` (a new
// file's content, a deleted file's, or an update's unified hunks). A change
// with no diff counts no lines and says so (`uncounted`), so no card claims
// a `+0 -0` nobody measured.
export function codexChangeRows(changes, cwd) {
  return (Array.isArray(changes) ? changes : []).map((change) => {
    const word = typeof change?.kind === "string" ? change.kind : change?.kind?.type;
    const kind = word === "add" || word === "delete" ? word : "update";
    const path = String(change?.path ?? "?");
    const movePath = change?.kind?.move_path ?? null;
    const row = {
      path: movePath ?? path,
      ...(movePath ? { from: path, was: relativePath(cwd, path), now: relativePath(cwd, movePath) } : {}),
      relPath: movePath ? `${relativePath(cwd, path)} → ${relativePath(cwd, movePath)}` : relativePath(cwd, path),
      kind,
      diff: "",
      added: 0,
      removed: 0,
    };
    if (typeof change?.diff !== "string") return { ...row, uncounted: true };
    const lines = change.diff.replace(/\n$/, "").split("\n");
    const body =
      kind === "add"
        ? lines.map((l) => `+${l}`)
        : kind === "delete"
          ? lines.map((l) => `-${l}`)
          : diffBody(change.diff);
    row.diff = body.join("\n");
    row.added = body.filter((l) => l.startsWith("+")).length;
    row.removed = body.filter((l) => l.startsWith("-")).length;
    return row;
  });
}

// The change lines of a diff written by someone else (a Codex app server
// change, an old `{path, diff}` patch input), without its file headers. A
// hunk's lines are read by the counts its `@@ -a,b +c,d @@` header gives, as
// git reads them, so a removed `-- note` (`--- note`) or an added `++i;`
// (`+++i;`) stays a change: only lines outside every hunk are headers. A
// diff with no `@@` at all (a hand written fixture) drops each `--- ` line that a
// `+++ ` line follows. Every diff this module builds itself is already
// bare and never comes through here.
export function diffBody(text) {
  const lines = String(text ?? "").replace(/\n$/, "").split("\n");
  if (!lines.some((l) => l.startsWith("@@"))) {
    const header = (i) => lines[i]?.startsWith("--- ") && lines[i + 1]?.startsWith("+++ ");
    return lines.filter((_, i) => !header(i) && !header(i - 1));
  }
  const body = [];
  let oldLeft = 0;
  let newLeft = 0;
  for (const line of lines) {
    if (line.startsWith("@@")) {
      // A bare `@@` (no counts) runs to the next header.
      const m = /^@@ -\d+(?:,(\d+))? \+\d+(?:,(\d+))? @@/.exec(line);
      oldLeft = m ? Number(m[1] ?? 1) : Infinity;
      newLeft = m ? Number(m[2] ?? 1) : Infinity;
      continue;
    }
    if (line.startsWith("\\") || (oldLeft <= 0 && newLeft <= 0)) continue;
    body.push(line);
    if (line.startsWith("-")) oldLeft -= 1;
    else if (line.startsWith("+")) newLeft -= 1;
    else {
      oldLeft -= 1;
      newLeft -= 1;
    }
  }
  return body;
}

// Whether a row's +N -N is known: not a change nobody counted (a Codex
// change with no diff, a deletion whose lines no result reported), which
// would read a false `+0 -0`. A measured empty file reads `+0 -0`, as
// Codex prints it.
export function countsKnown(row) {
  return !row.uncounted;
}

// A change nobody counted still says what happened to its file, muted
// where its count would sit: "added", "deleted" or "edited", so no row of
// a card sits blank beside siblings that name theirs.
function kindWord(row) {
  return row.kind === "add" ? "added" : row.kind === "delete" ? "deleted" : "edited";
}

export function kindTag(row) {
  const span = document.createElement("span");
  span.className = "file-row-kind";
  span.textContent = kindWord(row);
  return span;
}

// One file's title inside a write card or an approval card: Codex's verb
// and path, then that file's own +N -N, hidden while nothing counted it.
// `dataset.path` keeps the bare path for a card that later unclaims it.
export function fileTitle(row) {
  const title = document.createElement("div");
  title.className = "tool-card-path";
  title.title = row.path;
  title.dataset.path = row.relPath ?? row.path;
  const text = document.createElement("span");
  text.className = "tool-card-path-text";
  text.textContent = changeTitle([row]);
  const stat = diffStatChip(row.added, row.removed, "tool-card-path-stat");
  stat.hidden = !countsKnown(row);
  title.append(text, stat);
  return title;
}

// The one `+N -M` element every diff surface shows (a tool card's header
// and its file sections, a files changed card's header and rows, an
// approval card's file titles), green and red by `.count-added` and
// `.count-removed`.
export function diffStatChip(added, removed, className = "tool-card-header-stat") {
  const span = document.createElement("span");
  span.className = className;
  const a = document.createElement("span");
  a.className = "count-added";
  a.textContent = `+${added}`;
  const r = document.createElement("span");
  r.className = "count-removed";
  r.textContent = `-${removed}`;
  span.append(a, " ", r);
  return span;
}

// The one number a single gutter shows for a hunk line: a removed line its
// old file's number, an added or context line the new file's, so the
// numbers below an added line read on from it.
export function gutterNumber(line) {
  return (line.type === "del" ? line.oldNo : line.newNo) ?? "";
}

// The one inline diff every transcript surface and the approval card draw
// Windowed to context lines with real line numbers
// (`hunksFromDiffText`), mono, a muted gap mark between hunks, a line-number
// gutter and `+`/`-` tints, never the raw unified-diff text.
export function renderInlineDiff(diffText) {
  const wrap = document.createElement("div");
  wrap.className = "inline-diff";
  const hunks = hunksFromDiffText(diffText);
  if (hunks.length === 0) {
    const pre = document.createElement("pre");
    pre.textContent = diffText;
    wrap.appendChild(pre);
    return wrap;
  }
  hunks.forEach((hunk, index) => {
    // No raw `@@ -1,0 +1,1 @@`, as Codex's diff shows line
    // numbers only; a later hunk opens under a muted gap mark.
    if (index > 0) {
      const header = document.createElement("div");
      header.className = "inline-diff-hunk-header";
      header.textContent = "⋮";
      header.setAttribute("aria-hidden", "true");
      wrap.appendChild(header);
    }
    for (const line of hunk.lines) {
      const lineEl = document.createElement("div");
      lineEl.className = `diff-line diff-${line.type === "context" ? "context" : line.type === "add" ? "added" : "removed"}`;
      const marker = line.type === "add" ? "+" : line.type === "del" ? "-" : " ";
      const lineNo = document.createElement("span");
      lineNo.className = "diff-line-no";
      lineNo.textContent = gutterNumber(line);
      lineEl.append(lineNo, document.createTextNode(`${marker}${line.text}`));
      wrap.appendChild(lineEl);
    }
  });
  return wrap;
}

// One row per file, as Codex's diff summary keeps it
// (`diff_render.rs`), however many calls touched the file this turn. Counts
// add up and the diffs join in call order; the kind reads the file's whole
// turn: deleted if its last change deleted it, added if its first created
// it, edited otherwise. A row keeps the first display path it had, so a
// rename's `old → new` survives a later edit of the new path. A file is
// known by `fileKey`, so `src/a.rs`, `./src/a.rs` and its absolute path
// under `cwd` are one file, carried on each row as `key`. A rename (`from`)
// takes in the row of the file it moved, as Codex's turn diff shows one
// file's net change: an edit of `a.rs` then its move to `b.rs` is one row,
// `a.rs → b.rs`, with both calls' counts. A rename onto a path that already
// has a row gives that row its `old → new`, since the old file is gone,
// unless that row already reads a rename of its own: `x.rs → b.rs` then
// `a.rs → b.rs` keeps the first, the one title a row has room for. A move
// back onto its origin (`a → b`, then `b → a`) reads the plain path. A row's
// `was` and `now` are its display paths, never parsed back out of `relPath`,
// and `from` the path its content had when the turn first touched it. A
// file deleted last reads one plain path: its origin when it was moved
// there ("Deleted a.rs" for `a.rs → b.rs` then a delete of `b.rs`), else its
// own. It claims no added lines, and its `-N` is the lines it held when the
// turn began, as Codex's turn diff compares the turn's start with its end:
// the delete's reported lines less the net lines the calls before it added,
// or no count when an uncounted call leaves that unknown. A move onto a
// file that was there before the turn (a row the turn did not create, or a
// destination `apply_patch` lists in `replaced`, carried as `overwrote`)
// loses that file, so once the moved file leaves again or is deleted, the
// lost one reads `Deleted` too, uncounted, and a lost file is never hidden.
// A delete whose origin path a new file took again folds into that file as
// an uncounted edit, since the path held a file before the turn. One the
// turn both created and deleted is dropped, as Codex's turn diff nets it
// out, but only when the server confirmed the add made a new file
// (`created`: an `apply_patch` Add its result does not list as `replaced`,
// a Write whose result says it created the file). An add over a file
// already there, or a Codex add nobody confirmed, stays a delete.
export function mergeRowsByPath(rows, cwd = null) {
  const byPath = new Map();
  // A file a move onto it lost, as its own uncounted delete.
  const lose = (path) => {
    const key = fileKey(cwd, path);
    if (byPath.has(key)) return;
    const relPath = relativePath(cwd, path);
    const none = { diff: "", added: 0, removed: 0, uncounted: true, net: 0, lost: [] };
    byPath.set(key, { path, relPath, key, kind: "delete", firstKind: "delete", ...none });
  };
  for (let row of rows) {
    const key = fileKey(cwd, row.path);
    const fromKey = row.from != null ? fileKey(cwd, row.from) : null;
    const moved = fromKey != null && fromKey !== key;
    // The lines this row adds to its content's count at turn start, or
    // null when nobody counted them.
    const counted = !row.uncounted && (row.kind !== "add" || row.created);
    let net = row.kind === "delete" ? 0 : counted ? row.added - row.removed : null;
    const source = moved ? byPath.get(fromKey) : undefined;
    if (source) {
      byPath.delete(fromKey);
      for (const path of source.lost) lose(path);
      const was = source.was ?? source.relPath ?? source.path;
      const now = row.now ?? row.relPath ?? row.path;
      const { was: _, now: __, ...rest } = row;
      net = source.net == null || net == null ? null : source.net + net;
      row = {
        ...rest,
        ...(was === now ? { relPath: now } : { relPath: `${was} → ${now}`, was, now }),
        added: source.added + row.added,
        removed: source.removed + row.removed,
        diff: [source.diff, row.diff].filter(Boolean).join("\n"),
        firstKind: source.firstKind,
        kind: source.firstKind === "add" ? "add" : row.kind,
        from: source.from ?? row.from,
        created: source.created,
        ...(source.uncounted ? { uncounted: true } : {}),
      };
    }
    const prior = byPath.get(key);
    if (!prior) {
      byPath.set(key, { firstKind: row.kind, ...row, key, net, lost: row.overwrote ? [row.path] : [] });
      continue;
    }
    if (row.kind === "delete") {
      byPath.delete(key);
      if (!prior.created) {
        const origin = prior.from ?? prior.path;
        const originKey = fileKey(cwd, origin);
        const held = row.uncounted || prior.net == null ? -1 : row.removed - prior.net;
        const occupant = byPath.get(originKey);
        if (occupant && occupant.kind !== "delete") {
          Object.assign(occupant, { kind: "update", firstKind: "update", created: false, uncounted: true });
        } else if (!occupant) {
          const { from: _f, was: _w, now: _n, uncounted: _u, ...rest } = prior;
          byPath.set(originKey, {
            ...rest,
            path: origin,
            relPath: originKey === key ? (prior.now ?? prior.relPath) : relativePath(cwd, origin),
            key: originKey,
            kind: "delete",
            added: 0,
            removed: Math.max(held, 0),
            diff: "",
            ...(held < 0 ? { uncounted: true } : {}),
          });
        }
      }
      for (const path of prior.lost) lose(path);
      continue;
    }
    prior.added += row.added;
    prior.removed += row.removed;
    prior.diff = [prior.diff, row.diff].filter(Boolean).join("\n");
    if (row.uncounted) prior.uncounted = true;
    if (moved) {
      // The moved file lands on a file with a row: that file is lost
      // unless the turn created it, and the row now holds the moved one.
      if (!prior.created) prior.lost.push(prior.from ?? prior.path);
      else prior.firstKind = row.firstKind ?? row.kind;
      prior.from = row.from;
      prior.created = row.created;
      prior.net = net;
      if (prior.was == null) {
        prior.relPath = row.relPath;
        prior.was = row.was;
        prior.now = row.now;
      }
    } else {
      // A file deleted earlier in the turn held none of its lines.
      const base = prior.kind === "delete" ? (prior.uncounted ? null : -prior.removed) : prior.net;
      prior.net = base == null || net == null ? null : base + net;
    }
    prior.kind = prior.firstKind === "add" ? "add" : "update";
  }
  return Array.from(byPath.values(), ({ firstKind, created, net, lost, overwrote, ...row }) => row);
}

// A file's identity for merging: its path from `cwd` (`relativePath`) with
// `.` segments dropped, `..` resolved and `/` as the one separator.
export function fileKey(cwd, path) {
  const parts = [];
  for (const seg of relativePath(cwd, path).replace(/\\/g, "/").split("/")) {
    if (seg === "." || (seg === "" && parts.length > 0)) continue;
    if (seg === ".." && parts.length > 0 && parts.at(-1) !== "..") parts.pop();
    else parts.push(seg);
  }
  return parts.join("/") || ".";
}

// A files changed card's title in Codex's verbs
// (`diff_render.rs`): "Added <file>", "Deleted <file>", "Edited <file>" for
// one file (a rename's display path already reads `old → new`), "Edited N
// files" for several. `rows` are `mergeRowsByPath`'s, one per file.
export function changeTitle(rows) {
  if (rows.length !== 1) return `Edited ${rows.length} files`;
  const [row] = rows;
  const verb = row.kind === "add" ? "Added" : row.kind === "delete" ? "Deleted" : "Edited";
  return `${verb} ${row.relPath ?? row.path}`;
}

// A delegated `Edit`'s or `Write`'s tool input turned into a files changed
// row (`{path, diff, added, removed}`, the same shape `patchRow` already
// builds for `apply_patch` in transcript.js): `Edit` diffs `old_string`
// against `new_string`; `Write` diffs empty against `content`, since the
// client has no earlier copy of the file to compare against.
export function delegatedEditRow(name, input) {
  const path = input?.file_path ?? input?.path ?? "?";
  if (name === "Write") {
    const { diff, added, removed } = unifiedDiff(null, input?.content ?? "");
    return { path, diff, added, removed };
  }
  const { diff, added, removed } = unifiedDiff(input?.old_string ?? "", input?.new_string ?? "");
  return { path, diff, added, removed };
}

// A row or card shows a path relative to the
// session's own cwd, the absolute kept only in a title attribute, so a 90
// character absolute does not fill the row. Backslashes normalise to `/`
// (Windows cwd, either separator in the tool's own path) before comparing;
// a path outside `cwd`, or no `cwd` at all, keeps the absolute rather than
// guess a `..` climb this client has no directory tree to verify.
export function relativePath(cwd, absPath) {
  if (absPath == null) return "";
  if (!cwd) return String(absPath);
  const norm = (p) => String(p).replace(/\\/g, "/").replace(/\/+$/, "");
  const base = norm(cwd).toLowerCase();
  const target = norm(absPath);
  if (target.toLowerCase() === base) return ".";
  if (target.toLowerCase().startsWith(`${base}/`)) return target.slice(base.length + 1);
  return String(absPath);
}

// The Review pane's diff had no context
// lines and no line numbers, the whole point of a diff review. Parses a
// row's bare diff (this module's own `unifiedDiff` output, a patch
// section's body, or `diffBody` of a foreign diff: a leading space is
// context, `+`/`-` a change) into the same {type, line} ops `diffLines`
// produces. A `---` or `+++` line is a change like any other here, a removed
// `-- note` or an added `++i;`; file headers were dropped where the diff came
// in. A leftover `@@` is dropped, since hunks are regenerated.
export function parseUnifiedDiff(diffText) {
  const ops = [];
  for (const line of String(diffText ?? "").split("\n")) {
    if (line === "") continue;
    if (line.startsWith("@@") || line.startsWith("\\")) continue;
    if (line.startsWith("+")) ops.push({ type: "add", line: line.slice(1) });
    else if (line.startsWith("-")) ops.push({ type: "del", line: line.slice(1) });
    else ops.push({ type: "context", line: line.startsWith(" ") ? line.slice(1) : line });
  }
  return ops;
}

// Assigns running old/new line numbers to a flat op list, then windows it
// down to `context` lines (default 3, a real `git diff`'s own default)
// before and after each run of changes, merging two runs into one hunk when
// the untouched span between them is short enough that trimming it would
// leave no gap worth a second header. A run of ops with no add or del at
// all (a content-free diff) returns no hunks, since there is nothing to
// show context around.
export function windowHunks(ops, context = 3) {
  let oldNo = 1;
  let newNo = 1;
  const annotated = ops.map((op) => {
    const entry = { type: op.type, text: op.line, oldNo: null, newNo: null };
    if (op.type === "context") {
      entry.oldNo = oldNo;
      entry.newNo = newNo;
      oldNo += 1;
      newNo += 1;
    } else if (op.type === "del") {
      entry.oldNo = oldNo;
      oldNo += 1;
    } else {
      entry.newNo = newNo;
      newNo += 1;
    }
    return entry;
  });
  const changeIdx = [];
  annotated.forEach((entry, i) => {
    if (entry.type !== "context") changeIdx.push(i);
  });
  if (changeIdx.length === 0) return [];
  const groups = [];
  let start = changeIdx[0];
  let end = changeIdx[0];
  for (let k = 1; k < changeIdx.length; k++) {
    const idx = changeIdx[k];
    if (idx - end <= 2 * context) {
      end = idx;
    } else {
      groups.push([start, end]);
      start = idx;
      end = idx;
    }
  }
  groups.push([start, end]);
  return groups.map(([s, e]) => {
    const from = Math.max(0, s - context);
    const to = Math.min(annotated.length - 1, e + context);
    const lines = annotated.slice(from, to + 1);
    const oldStart = lines.find((l) => l.oldNo != null)?.oldNo ?? 1;
    const newStart = lines.find((l) => l.newNo != null)?.newNo ?? 1;
    const oldCount = lines.filter((l) => l.oldNo != null).length;
    const newCount = lines.filter((l) => l.newNo != null).length;
    return { header: `@@ -${oldStart},${oldCount} +${newStart},${newCount} @@`, lines };
  });
}

// Parse-then-window in one call, the shape `diff-pane.js`'s renderer wants
// straight from a row's own `diff` string.
export function hunksFromDiffText(diffText, context = 3) {
  return windowHunks(parseUnifiedDiff(diffText), context);
}

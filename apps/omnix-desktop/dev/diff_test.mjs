// Asserts the LCS line diff's added and
// removed counts on three cases. Run with `node apps/omnix-desktop/dev/diff_test.mjs`
// from the repo root.
//
// Asserts `windowHunks` trims a long run of
// context down to three lines each side of a change and numbers both old
// and new lines correctly.

import {
  changeTitle,
  codexChangeRows,
  countsKnown,
  delegatedEditRow,
  diffBody,
  fileKey,
  gutterNumber,
  hunksFromDiffText,
  mergeRowsByPath,
  parseApplyPatchSections,
  parseUnifiedDiff,
  patchFileRows,
  unifiedDiff,
  windowHunks,
} from "../ui/js/diff.js";

let failures = 0;

function check(name, actual, expected) {
  const a = JSON.stringify(actual);
  const e = JSON.stringify(expected);
  if (a !== e) {
    failures += 1;
    // The exit is 1 from the first failure on, whatever ends
    // the run after it (the closing count, a throw, an early exit), so no
    // gate reads a failed case as green.
    process.exitCode = 1;
    console.error(`FAIL ${name}: got ${a}, want ${e}`);
  } else {
    console.log(`ok   ${name}`);
  }
}

// Case 1: a pure Write with no prior content counts every line added.
{
  const row = delegatedEditRow("Write", { file_path: "a.txt", content: "one\ntwo\nthree" });
  check("write, no prior content, all added", { added: row.added, removed: row.removed }, { added: 3, removed: 0 });
}

// Case 2: an Edit that changes one line in the middle counts one added and
// one removed, the rest as context.
{
  const { added, removed } = unifiedDiff("alpha\nbeta\ngamma", "alpha\nBETA\ngamma");
  check("edit, one line changed", { added, removed }, { added: 1, removed: 1 });
}

// Case 3: an Edit that only inserts a line, with the old lines untouched
// and reappearing after it, counts one added and zero removed.
{
  const { added, removed } = unifiedDiff("first\nsecond", "first\ninserted\nsecond");
  check("edit, pure insertion", { added, removed }, { added: 1, removed: 0 });
}

// Case 4: six unchanged lines each side of a
// one line change trims to three lines of context per side, numbered from
// 1, with the change itself carrying only the number it has on its own
// side (old for a del, new for an add).
{
  const oldText = ["a", "b", "c", "d", "e", "f", "OLD", "g", "h", "i", "j", "k", "l"].join("\n");
  const newText = ["a", "b", "c", "d", "e", "f", "NEW", "g", "h", "i", "j", "k", "l"].join("\n");
  const hunks = windowHunks(parseUnifiedDiff(unifiedDiff(oldText, newText).diff));
  check("context trimmed to 3 lines each side", hunks.length, 1);
  const kinds = hunks[0].lines.map((l) => l.type);
  check(
    "3 context, del, add, 3 context",
    kinds,
    ["context", "context", "context", "del", "add", "context", "context", "context"],
  );
  const contextBefore = hunks[0].lines.slice(0, 3);
  check("context before starts numbering from the trimmed line, not line 1", {
    old: contextBefore.map((l) => l.oldNo),
    new: contextBefore.map((l) => l.newNo),
  }, { old: [4, 5, 6], new: [4, 5, 6] });
}

// The inline diff's single gutter: a removed line shows its old number, an
// added line and every context line the new file's, so after one line added
// at 15 the next context line reads 16, and a replaced line reads its old
// number on the `-` row and its new one on the `+` row.
{
  const oldText = Array.from({ length: 20 }, (_, i) => `line ${i + 1}`).join("\n");
  const lines = oldText.split("\n");
  lines.splice(14, 0, "added at 15");
  lines[19] = "line 19 changed";
  const hunks = windowHunks(parseUnifiedDiff(unifiedDiff(oldText, lines.join("\n")).diff));
  const gutter = hunks.flatMap((h) =>
    h.lines.map((l) => `${gutterNumber(l)}${l.type === "add" ? "+" : l.type === "del" ? "-" : " "}`),
  );
  check(
    "single gutter: context and added lines carry the new number",
    gutter,
    ["12 ", "13 ", "14 ", "15+", "16 ", "17 ", "18 ", "19 ", "19-", "20+", "21 "],
  );
  check(
    "single gutter: only a removed line shares its number with the line above",
    new Set(gutter.map((g) => g.slice(0, -1))).size === gutter.length - 1,
    true,
  );
}

// `parseApplyPatchSections` splits Codex's own multi-file
// `apply_patch` text into one row per `Add`/`Update`/`Delete File` section,
// in patch order, each with its own added/removed count.
{
  const patch = [
    "*** Begin Patch",
    "*** Add File: new.txt",
    "+hello",
    "+world",
    "*** Update File: keep.txt",
    "@@",
    " one",
    "-two",
    "+TWO",
    " three",
    "*** Delete File: gone.txt",
    "*** End Patch",
  ].join("\n");
  const sections = parseApplyPatchSections(patch);
  check(
    "apply_patch: one section per file, in patch order",
    sections.map((s) => [s.path, s.kind]),
    [
      ["new.txt", "add"],
      ["keep.txt", "update"],
      ["gone.txt", "delete"],
    ],
  );
  check("apply_patch: Add File counts every line added", { added: sections[0].added, removed: sections[0].removed }, { added: 2, removed: 0 });
  check("apply_patch: Add File diff is +-prefixed, ready for parseUnifiedDiff", sections[0].diff, "+hello\n+world");
  check("apply_patch: Update File counts the one add and one del", { added: sections[1].added, removed: sections[1].removed }, { added: 1, removed: 1 });
  check("apply_patch: Update File's @@ marker is dropped from the diff text", sections[1].diff, " one\n-two\n+TWO\n three");
  check("apply_patch: Delete File carries no diff text", sections[2].diff, "");
}

// An empty body line inside an Add File section is a blank line the server
// writes, so it counts; a last empty line is only the closing line feed.
{
  const sections = parseApplyPatchSections(
    ["*** Begin Patch", "*** Add File: a.txt", "+x", "", "+y", "", "*** End Patch"].join("\n"),
  );
  check("apply_patch: an Add File's blank line counts as the server writes it", sections[0].added, 3);
  check("apply_patch: an Add File's blank line is a + line", sections[0].diff, "+x\n+\n+y");
}

// A `*** Move to:` line right under an Update header renames the
// file; its row is keyed by the new path and reads `old → new`.
{
  const patch = [
    "*** Begin Patch",
    "*** Update File: src/old.txt",
    "*** Move to: src/new.txt",
    "@@",
    "-alpha",
    "+ALPHA",
    " beta",
    "*** End Patch",
  ].join("\n");
  const [section] = parseApplyPatchSections(patch);
  check("move: the section keeps both paths", [section.path, section.movePath], ["src/old.txt", "src/new.txt"]);
  check("move: its hunk still counts", { added: section.added, removed: section.removed }, { added: 1, removed: 1 });
  const [row] = patchFileRows(patch, "C:/work");
  check("move: row keyed by the new path, shown old → new", [row.path, row.relPath], ["src/new.txt", "src/old.txt → src/new.txt"]);
  check("move: title", changeTitle([row]), "Edited src/old.txt → src/new.txt");
}

// Codex's verbs for one file, "Edited N files" for several.
{
  const row = (path, kind) => ({ path, relPath: path, kind, diff: "", added: 1, removed: 0 });
  check("title: added", changeTitle([row("a.txt", "add")]), "Added a.txt");
  check("title: deleted", changeTitle([row("a.txt", "delete")]), "Deleted a.txt");
  check("title: edited", changeTitle([row("a.txt", "update")]), "Edited a.txt");
  check("title: a delegated Edit carries no kind", changeTitle([row("a.txt", undefined)]), "Edited a.txt");
  check("title: several files, even all added", changeTitle([row("a.txt", "add"), row("b.txt", "add")]), "Edited 2 files");
}

// One row per file however many calls touched it this turn.
{
  const rows = mergeRowsByPath([
    { path: "a.txt", relPath: "a.txt", kind: "add", diff: "+x", added: 1, removed: 0 },
    { path: "b.txt", relPath: "b.txt", kind: "update", diff: "-y\n+Y", added: 1, removed: 1 },
    { path: "a.txt", relPath: "a.txt", kind: "update", diff: "+z", added: 1, removed: 0 },
  ]);
  check("merge: one row per path, first seen order", rows.map((r) => r.path), ["a.txt", "b.txt"]);
  check("merge: counts add up and a file added then edited stays added", [rows[0].added, rows[0].kind, rows[0].diff], [2, "add", "+x\n+z"]);
  check("merge: a single row's title names the file", changeTitle(mergeRowsByPath([rows[1], rows[1]])), "Edited b.txt");
  const gone = mergeRowsByPath([
    { path: "c.txt", relPath: "c.txt", kind: "update", diff: "+c", added: 1, removed: 0 },
    { path: "c.txt", relPath: "c.txt", kind: "delete", diff: "", added: 0, removed: 0 },
  ]);
  check("merge: a file edited then deleted reads deleted", changeTitle(gone), "Deleted c.txt");
}

// A Codex `file_change` item's files, in `codex exec --json`'s
// shape (a word for `kind`, no diff) and the app server's (`{type,
// move_path}` and a diff).
{
  const exec = codexChangeRows(
    [
      { path: "C:/work/new.txt", kind: "add" },
      { path: "C:/work/old.txt", kind: "delete" },
      { path: "C:/work/src/a.rs", kind: "update" },
    ],
    "C:/work",
  );
  check("codex: paths relative to cwd", exec.map((r) => r.relPath), ["new.txt", "old.txt", "src/a.rs"]);
  check("codex: kinds in Codex's words", exec.map((r) => r.kind), ["add", "delete", "update"]);
  check("codex: no diff counts nothing", exec.map(countsKnown), [false, false, false]);
  check("codex: one added file reads Added", changeTitle([exec[0]]), "Added new.txt");
  const server = codexChangeRows(
    [
      { path: "a.txt", kind: { type: "add" }, diff: "alpha\nbeta\n" },
      { path: "m.txt", kind: { type: "update", move_path: "n.txt" }, diff: "@@ -1 +1 @@\n-old\n+new\n" },
      { path: "z.txt", kind: { type: "delete" }, diff: "gone\n" },
    ],
    null,
  );
  check(
    "codex: a diff counts its lines",
    server.map((r) => [r.path, r.relPath, r.added, r.removed, countsKnown(r)]),
    [
      ["a.txt", "a.txt", 2, 0, true],
      ["n.txt", "m.txt → n.txt", 1, 1, true],
      ["z.txt", "z.txt", 0, 1, true],
    ],
  );
  check("codex: an update's diff drops its hunk header", server[1].diff, "-old\n+new");
  check("codex: uncounted survives a merge", mergeRowsByPath([exec[2], { ...exec[2], uncounted: undefined }])[0].uncounted, true);
}

// A patch's deletion counts nothing until its result reports the
// lines the file held; a measured empty file then reads +0 -0, as Codex's
// `Deleted c.txt (+0 -0)`.
{
  const [gone] = patchFileRows("*** Begin Patch\n*** Delete File: c.txt\n*** End Patch", null);
  check("patch: a deletion is uncounted until measured", countsKnown(gone), false);
  const measured = { ...gone, removed: 0 };
  delete measured.uncounted;
  check("patch: a measured empty deletion is counted", countsKnown(measured), true);
}

// A changed line that starts with `--` or `++` is a
// change, never a file header, on every path a diff comes in by.
{
  const ops = (diff) => parseUnifiedDiff(diff).map((op) => `${op.type}:${op.line}`);
  const sql = delegatedEditRow("Edit", { file_path: "q.sql", old_string: "-- old note\nselect 1;", new_string: "select 1;" });
  check("dashes: an Edit removing `-- x` counts it", [sql.added, sql.removed], [0, 1]);
  check("dashes: its diff parses the removed line", ops(sql.diff), ["del:-- old note", "context:select 1;"]);
  check("dashes: its diff has a hunk to draw", hunksFromDiffText(sql.diff).length, 1);
  const md = delegatedEditRow("Edit", { file_path: "a.md", old_string: "# A\n\n---\n\n# B", new_string: "# A\n\n# B" });
  check("dashes: an Edit dropping a markdown rule counts -2", [md.added, md.removed], [0, 2]);
  check(
    "dashes: the removed rule keeps its line number",
    hunksFromDiffText(md.diff)[0].lines.filter((l) => l.type === "del").map((l) => [l.oldNo, l.text]),
    [
      [3, "---"],
      [4, ""],
    ],
  );
  const [inc] = patchFileRows("*** Begin Patch\n*** Update File: c.c\n@@\n x;\n+++i;\n*** End Patch", null);
  check("dashes: apply_patch adding `++i;` counts +1", [inc.added, inc.removed], [1, 0]);
  check("dashes: and draws it as an added line", ops(inc.diff), ["context:x;", "add:++i;"]);
  const [codex] = codexChangeRows([{ path: "q.sql", kind: { type: "update" }, diff: "@@ -1,2 +1,1 @@\n--- old note\n select 1;\n" }], null);
  check("dashes: a Codex hunk removing `-- x` counts it", [codex.added, codex.removed, codex.diff], [0, 1, "--- old note\n select 1;"]);
  const [headed] = codexChangeRows(
    [{ path: "q.sql", kind: { type: "update" }, diff: "--- a/q.sql\n+++ b/q.sql\n@@ -1,2 +1,2 @@\n--- old\n+++new\n keep\n\\ No newline at end of file\n" }],
    null,
  );
  check("dashes: a Codex diff's own headers drop, its changes stay", [headed.added, headed.removed, headed.diff], [1, 1, "--- old\n+++new\n keep"]);
  check("diffBody: an old fixture's header pair drops", diffBody("--- a/x\n+++ b/x\n-a\n+b"), ["-a", "+b"]);
}

// One file is one row however its path is spelled, and
// an edit then a rename of it is one row with both calls' counts.
{
  check("fileKey: ./ and an absolute path under cwd are one key", [fileKey("C:/w", "./src/a.rs"), fileKey("C:/w", "C:\\w\\src\\a.rs"), fileKey("C:/w", "src/x/../a.rs")], ["src/a.rs", "src/a.rs", "src/a.rs"]);
  const spelled = mergeRowsByPath(
    [
      { path: "src/a.rs", relPath: "src/a.rs", diff: "+a", added: 1, removed: 0 },
      { path: "C:/w/src/a.rs", relPath: "src/a.rs", diff: "+b", added: 1, removed: 0 },
    ],
    "C:/w",
  );
  check("merge: two spellings of one file are one row", spelled.map((r) => [r.key, r.added]), [["src/a.rs", 2]]);
  const edit = patchFileRows("*** Begin Patch\n*** Update File: a.rs\n@@\n-x\n+y\n*** End Patch", null);
  const move = patchFileRows("*** Begin Patch\n*** Update File: a.rs\n*** Move to: b.rs\n@@\n z\n*** End Patch", null);
  const renamed = mergeRowsByPath([...edit, ...move]);
  check("merge: an edit then a rename is one row", renamed.length, 1);
  check("merge: that row reads old → new with both calls' counts", [changeTitle(renamed), renamed[0].added, renamed[0].removed], ["Edited a.rs → b.rs", 1, 1]);
  check("merge: and keeps both diffs", renamed[0].diff, "-x\n+y\n z");
  const sameMove = patchFileRows(
    "*** Begin Patch\n*** Update File: a.rs\n@@\n-x\n+y\n*** Update File: a.rs\n*** Move to: b.rs\n@@\n z\n*** End Patch",
    null,
  );
  check("merge: one patch's update then move of a file is one row", changeTitle(mergeRowsByPath(sameMove)), "Edited a.rs → b.rs");
  const editB = patchFileRows("*** Begin Patch\n*** Update File: b.rs\n@@\n-p\n+q\n*** End Patch", null);
  const ontoB = mergeRowsByPath([...editB, ...move]);
  check("merge: a rename onto an edited path names the old file", [ontoB.length, changeTitle(ontoB)], [1, "Edited a.rs → b.rs"]);
  check("merge: and keeps both calls' counts", [ontoB[0].added, ontoB[0].removed], [1, 1]);
  const moveX = patchFileRows("*** Begin Patch\n*** Update File: x.rs\n*** Move to: b.rs\n@@\n z\n*** End Patch", null);
  check("merge: a rename onto a renamed row keeps the first move", changeTitle(mergeRowsByPath([...moveX, ...move])), "Edited x.rs → b.rs");
  const back = patchFileRows("*** Begin Patch\n*** Update File: b.rs\n*** Move to: a.rs\n@@\n z\n*** End Patch", null);
  check("merge: a move back onto its origin reads the plain path", changeTitle(mergeRowsByPath([...move, ...back])), "Edited a.rs");
  const arrowed = patchFileRows("*** Begin Patch\n*** Update File: p → q.rs\n*** Move to: r.rs\n@@\n z\n*** End Patch", null);
  const arrowedThen = patchFileRows("*** Begin Patch\n*** Update File: r.rs\n*** Move to: s.rs\n@@\n z\n*** End Patch", null);
  check("merge: a name holding an arrow survives a chained move", changeTitle(mergeRowsByPath([...arrowed, ...arrowedThen])), "Edited p → q.rs → s.rs");
  const delB = patchFileRows("*** Begin Patch\n*** Delete File: b.rs\n*** End Patch", null);
  const movedThenDeleted = mergeRowsByPath([...move, ...delB]);
  check("merge: a move then a delete names the moved file, the one lost", changeTitle(movedThenDeleted), "Deleted a.rs");
  check("merge: and keys it by that file", [movedThenDeleted[0].path, movedThenDeleted[0].key], ["a.rs", "a.rs"]);
  const moveOn = patchFileRows("*** Begin Patch\n*** Update File: b.rs\n*** Move to: c.rs\n@@\n z\n*** End Patch", null);
  const delC = patchFileRows("*** Begin Patch\n*** Delete File: c.rs\n*** End Patch", null);
  check("merge: a chained move then a delete names the first file", changeTitle(mergeRowsByPath([...move, ...moveOn, ...delC])), "Deleted a.rs");
  check("merge: an edited then deleted file keeps its own path", changeTitle(mergeRowsByPath([...editB, ...delB])), "Deleted b.rs");
  const addN = patchFileRows("*** Begin Patch\n*** Add File: n.rs\n+n\n*** End Patch", null);
  const delN = patchFileRows("*** Begin Patch\n*** Delete File: n.rs\n*** End Patch", null);
  const createdN = addN.map((row) => ({ ...row, created: true }));
  check("merge: a file created then deleted nets out of the turn", mergeRowsByPath([...createdN, ...editB, ...delN]).map((r) => r.path), ["b.rs"]);
  check("merge: an add nobody confirmed new, then deleted, reads deleted", changeTitle(mergeRowsByPath([...addN, ...delN])), "Deleted n.rs");
  const moveN = patchFileRows("*** Begin Patch\n*** Update File: n.rs\n*** Move to: m.rs\n@@\n z\n*** End Patch", null);
  const delM = patchFileRows("*** Begin Patch\n*** Delete File: m.rs\n*** End Patch", null);
  check("merge: a created file moved then deleted nets out", mergeRowsByPath([...createdN, ...moveN, ...delM]), []);
  const addM = patchFileRows("*** Begin Patch\n*** Add File: m.rs\n+m\n*** End Patch", null).map((row) => ({ ...row, created: true }));
  const aOntoM = patchFileRows("*** Begin Patch\n*** Update File: a.rs\n*** Move to: m.rs\n@@\n z\n*** End Patch", null);
  check("merge: a file moved onto a created one, then deleted, names the moved file", changeTitle(mergeRowsByPath([...addM, ...aOntoM, ...delM])), "Deleted a.rs");
  check("merge: no row carries the internal created flag", "created" in mergeRowsByPath(createdN)[0], false);

  // A deleted file claims no added lines and counts the
  // lines it held at turn start, and a move onto a file already there
  // never hides the file it lost.
  const counted = (rows) => rows.map((r) => [r.relPath, r.kind, r.added, r.removed, !!r.uncounted]);
  const upd = { path: "a.rs", relPath: "a.rs", kind: "update", diff: "+1\n+2\n+3\n-x", added: 3, removed: 1 };
  const del = { path: "a.rs", relPath: "a.rs", kind: "delete", diff: "", added: 0, removed: 12 };
  check("merge: an edit then a delete counts the file's lines at turn start", counted(mergeRowsByPath([upd, del])), [["a.rs", "delete", 0, 10, false]]);
  const delBCounted = delB.map((r) => ({ ...r, removed: 1, uncounted: undefined }));
  const moveXY = patchFileRows("*** Begin Patch\n*** Update File: a.rs\n*** Move to: b.rs\n@@\n-x\n+y\n*** End Patch", null);
  check("merge: a move then a delete claims no added lines", counted(mergeRowsByPath([...moveXY, ...delBCounted])), [["a.rs", "delete", 0, 1, false]]);
  check("merge: an uncounted call before a delete leaves it uncounted", counted(mergeRowsByPath([{ ...upd, uncounted: true }, del])), [["a.rs", "delete", 0, 0, true]]);
  const moveOver = move.map((r) => ({ ...r, overwrote: true }));
  check("merge: a move onto an existing file then its delete names both files (D)", counted(mergeRowsByPath([...moveOver, ...delB])).map((r) => r.slice(0, 2)), [["a.rs", "delete"], ["b.rs", "delete"]]);
  check("merge: an edited file a move lands on, then deleted, names both files (E)", counted(mergeRowsByPath([...editB, ...move, ...delB])).map((r) => r.slice(0, 2)), [["a.rs", "delete"], ["b.rs", "delete"]]);
  check("merge: a move onto an existing file keeps its rename row", changeTitle(mergeRowsByPath(moveOver)), "Edited a.rs → b.rs");
  check("merge: a file lost to a move reads deleted once the moved file moves on", counted(mergeRowsByPath([...moveOver, ...moveOn])).map((r) => r.slice(0, 2)), [["b.rs", "delete"], ["a.rs → c.rs", "update"]]);
  const addA = patchFileRows("*** Begin Patch\n*** Add File: a.rs\n+new\n*** End Patch", null).map((row) => ({ ...row, created: true }));
  check("merge: a moved file deleted after its origin was added again reads as an edit of the origin (H)", counted(mergeRowsByPath([...move, ...addA, ...delB])), [["a.rs", "update", 1, 0, true]]);
  check("merge: no row carries the internal fields", Object.keys(mergeRowsByPath([...moveOver, ...delB])[1]).filter((k) => ["net", "lost", "overwrote", "firstKind"].includes(k)), []);
}

// A prompt a UserPromptSubmit hook blocked ends in `turn.done`
// with no `usage`; the next turn still draws exactly one "Worked for"
// divider, and the blocked one draws none.
{
  globalThis.location ??= { search: "" };
  globalThis.window ??= {};
  const { Transcript } = await import("../ui/js/transcript.js");
  const t = Object.create(Transcript.prototype);
  Object.assign(t, {
    turnDonePending: false,
    pendingUsage: null,
    turnPatches: [],
    completedTurns: 0,
    pendingToolCalls: new Map(),
    pendingApprovalInputs: new Map(),
    checkpointFiles: [],
    undoCards: { setBusy() {} },
  });
  let dividers = 0;
  const drawn = [];
  for (const name of ["finishPartial", "dropThinkingMarker", "resetConsecutive", "pushUserTurn"]) {
    t[name] = () => {};
  }
  t.pushNotificationCard = (text) => drawn.push(["card", text]);
  t.pushNotice = (text, isError) => drawn.push(["notice", text, isError]);
  t.pushWorkedForDivider = () => { dividers += 1; };
  t.apply("error", { message: "Blocked by a UserPromptSubmit hook: no", hook: true });
  t.apply("turn.done", { stop: { type: "other", reason: "blocked" } });
  check("a blocked prompt draws no divider", dividers, 0);
  check("a blocked prompt is the shared notice line, not the accent card",
    drawn, [["notice", "Blocked by a UserPromptSubmit hook: no", true]]);
  t.apply("user", { text: "next" });
  t.apply("usage", { input: 1, output: 1 });
  t.apply("turn.done", { stop: { type: "end_turn" } });
  check("the turn after a blocked prompt draws one divider", dividers, 1);
}

// A typed spawn's card names its agent type first, in either
// harness's field names, and the Background tasks card heads with it.
{
  const { spawnAgentFields, spawnHeading, agentNoteLines, Transcript } = await import("../ui/js/transcript.js");
  check("a typed child's note is drawn one sentence per line",
    agentNoteLines({ cwd: "/w", agent: { name: "r", note: "Agent r asks for opus.\nAgent r sets hooks." } }),
    ["Agent r asks for opus.", "Agent r sets hooks."]);
  check("a session item with no note draws nothing", agentNoteLines({ cwd: "/w" }), []);
  const { approvalFields, questionTitle } = await import("../ui/js/approval.js");
  for (const name of ["spawn_agent", "mcp__omnix__spawn_agent"]) {
    check(`the ${name} approval card reads as fields, the agent type first`,
      approvalFields(name, { task: "review it", subagent_type: "reviewer" }),
      [["Agent", "reviewer"], ["Task", "review it"]]);
  }
  check("another tool's approval card keeps its own body", approvalFields("apply_patch", {}), null);
  check("spawn_agent card leads with the agent type",
    spawnAgentFields({ task: "review it", subagent_type: "reviewer", background: true }),
    [["Agent", "reviewer"], ["Task", "review it"], ["Runs", "in the background"]]);
  check("spawn_agent card reads Claude Code's field names",
    spawnAgentFields({ prompt: "review it", run_in_background: false }),
    [["Task", "review it"], ["Runs", "until it answers"]]);
  check("a spawn heads with its type and description",
    spawnHeading({ description: "Review", subagent_type: "reviewer", task: "look at it" }), "reviewer(Review)");
  check("an untyped spawn heads as Agent",
    spawnHeading({ description: "Review" }), "Agent(Review)");
  check("a spawn with no description heads with its task",
    spawnHeading({ task: "look at it", subagent_type: "reviewer" }), "reviewer(look at it)");
  check("a spawn heads in Claude Code's field names too",
    spawnHeading({ prompt: "look at it" }), "Agent(look at it)");
  check("a long multi-line task heads with its first line cut to 60",
    spawnHeading({ task: `${"x".repeat(70)}\nsecond paragraph\nthird` }),
    `Agent(${"x".repeat(60)}…)`);
  check("a long task's approval title stays one short line",
    questionTitle("spawn_agent", { task: `Read every file.\n\n${"y".repeat(500)}` }),
    "Allow Agent(Read every file.)?");
  for (const name of ["spawn_agent", "mcp__omnix__spawn_agent"]) {
    check(`the ${name} approval card is titled with its heading`,
      questionTitle(name, { task: "review it", subagent_type: "reviewer", description: "Review" }),
      "Allow reviewer(Review)?");
  }
  check("another tool's approval title keeps its name", questionTitle("recall", {}), "Allow recall?");

  // Two typed spawns given the same task in one message stay two rows:
  // only the bridge's own copy of the same call is its duplicate.
  const t = Object.create(Transcript.prototype);
  const python = { task: "Review the diff", subagent_type: "python-reviewer", description: "Review" };
  const flutter = { task: "Review the diff", subagent_type: "flutter-reviewer", description: "Review" };
  // `twinOf` pairs a delegated call with its own-loop twin.
  t.openTwins = [{ id: "a", name: "spawn_agent", input: python, matched: false }];
  t.pendingToolCalls = new Map([["a", {}]]);
  const twin = (input) => t.twinOf({ id: "b", name: "mcp__omnix__spawn_agent", input }) !== null;
  check("a same task spawn of another type is no duplicate", twin(flutter), false);
  check("a same task spawn of another description is no duplicate",
    twin({ ...python, description: "Check" }), false);
  check("the bridge's copy of the same spawn is its duplicate", twin({ ...python }), true);
}
{
  const { kindLabel, groupToRow } = await import("../ui/js/rightcol.js");
  const row = groupToRow({ id: "t1", description: "Review", subagentType: "reviewer", startedAt: 0, endedAt: null, rowCount: 0, lastVerb: null, lastChip: null, done: false });
  check("a delegated subagent's card names its agent too", kindLabel(row.kind, row.agent), "Agent · reviewer");
  check("a typed child card names its agent", kindLabel("agent", "reviewer"), "Agent · reviewer");
  check("an untyped child card stays Agent", kindLabel("agent", null), "Agent");
}

// A folded exec preview counts only the rows it really hides.
{
  const { previewHidden } = await import("../ui/js/exec.js");
  check("12 uncut rows hide the 2 between the first and last five", previewHidden(12), 2);
  check("3 uncut rows hide nothing", previewHidden(3), 0);
  check("a cut head of 2 rows and a tail of 20 hide 15", previewHidden(2, 20), 15);
  check("a cut head and tail of 5 rows each hide nothing", previewHidden(5, 5), 0);
  const { moreLabel } = await import("../ui/js/exec.js");
  check("one hidden line is said as one", moreLabel(1), "… +1 line");
  check("more read as lines", moreLabel(2), "… +2 lines");
}

// A call closed by its result ran until that result's `ts`,
// less its parked span.
{
  const { callElapsed } = await import("../ui/js/transcript.js");
  check("a settled call ran until the settling item", callElapsed({ startedAt: 1000, parkedAt: null, parkedMs: 0 }, 3000), 2000);
  check("a parked span is left out", callElapsed({ startedAt: 1000, parkedAt: null, parkedMs: 500 }, 3000), 1500);
  check("a still parked call stops counting at its park", callElapsed({ startedAt: 1000, parkedAt: 2500, parkedMs: 0 }, 3000), 1500);
}

// A replayed fork that settles a background child (its own
// agent_done call, then the `forked: "source"` result) stays idle.
{
  const states = [];
  const saved = globalThis.document;
  globalThis.document = { dispatchEvent: (e) => states.push(e.detail.state) };
  const { StatusLine } = await import("../ui/js/status.js");
  const status = new StatusLine();
  status.apply("tool.call", { id: "c1", name: "spawn_agent", input: { background: true } });
  status.apply("fork", { source: "s0", at_item: 6, title: "Plan the release" });
  status.apply("tool.call", { id: "fork-c7", name: "agent_done", input: { child_id: "c7" } });
  status.apply("tool.result", { id: "fork-c7", is_error: true, content: "", forked: "source" });
  check("a fork's settle pair leaves it idle", states.at(-1), "idle");
  globalThis.document = saved;
}

// A silent CLI's `turn.stalled` is a muted notice
// line, `No output for N min`, that goes once any later item of the turn
// arrives (output resumed); seconds under a minute.
{
  const { Transcript, stalledText } = await import("../ui/js/transcript.js");
  check("an hour of silence reads in minutes", stalledText(3659), "No output for 60 min");
  check("a short silence reads in seconds", stalledText(45), "No output for 45 s");
  check("a missing count reads zero", stalledText(undefined), "No output for 0 s");
  const t = Object.create(Transcript.prototype);
  for (const name of ["finishPartial", "updateJumpPill", "dispatchAgentGroups", "resetConsecutive"]) {
    t[name] = () => {};
  }
  Object.assign(t, {
    undoCards: { clear() {}, setBusy() {} },
    pendingToolCalls: new Map(),
    agentGroups: new Map(),
    onFilesChanged: () => {},
  });
  let removed = 0;
  t.pushNotice = (text, isError) => {
    t.lines.push({ kind: "notice", text, isError, el: { remove: () => { removed += 1; } } });
  };
  // A silence line left by the session before a switch is forgotten with
  // it: the next session's first item removes nothing it drew.
  t.resetSession("s0");
  t.apply("turn.stalled", { silent_secs: 120 });
  t.resetSession("s1");
  t.pushNotice("Forked from ");
  t.apply("usage", { input: 1, output: 1 });
  check("a reset forgets the last session's silence line", [removed, t.lines.length], [0, 1]);
  t.resetSession("s2");
  t.apply("turn.stalled", { silent_secs: 3600 });
  check("the silence line is drawn in the default notice ink",
    t.lines.map((l) => [l.text, l.isError]), [["No output for 60 min", undefined]]);
  t.apply("usage", { input: 1, output: 1 });
  check("a later item of the turn removes it", [removed, t.lines.length], [1, 0]);
}

// The usage guard's `turn.guard` is one notice line naming the
// provider, both readings and the tokens the turn counted.
{
  const { Transcript, guardText } = await import("../ui/js/transcript.js");
  const data = { provider: "claude_code", window: "five_hour", from: 10, to: 60.4, tokens_in_window: 1500 };
  check("a guard line names the move and the tokens", guardText(data),
    "Quota moved from 10% to 60% on claude_code while this turn used 1500 tokens");
  check("an uncounted span says so, never zero", guardText({ ...data, tokens_in_window: null }),
    "Quota moved from 10% to 60% on claude_code, the turn's tokens not counted yet");
  const t = Object.create(Transcript.prototype);
  for (const name of ["finishPartial", "updateJumpPill", "dispatchAgentGroups", "resetConsecutive"]) {
    t[name] = () => {};
  }
  Object.assign(t, {
    undoCards: { clear() {}, setBusy() {} },
    pendingToolCalls: new Map(),
    agentGroups: new Map(),
    onFilesChanged: () => {},
  });
  t.pushNotice = (text, isError) => t.lines.push({ kind: "notice", text, isError });
  t.resetSession("s9");
  t.apply("turn.guard", data);
  check("the item draws as a notice, not an error",
    t.lines.map((l) => [l.kind, l.text, l.isError]),
    [["notice", "Quota moved from 10% to 60% on claude_code while this turn used 1500 tokens", undefined]]);
}

// A `monitor.event` is one muted line per batch, its
// count and first line, in the terminal's words
// (`tui::parity_tests::a_monitor_event_is_one_muted_line_in_the_desktops_words`).
{
  const { monitorText } = await import("../ui/js/items.js");
  const { Transcript } = await import("../ui/js/transcript.js");
  const data = { monitor: "mon-3", description: "the build", lines: ["BUILD FAILED", "exit 2"], ended: false };
  check("monitor-tool: a batch names its monitor, count and first line", monitorText(data),
    "monitor mon-3: 2 lines: BUILD FAILED");
  check("monitor-tool: one line is singular",
    monitorText({ monitor: "mon-3", lines: ["[monitor mon-3 exited with code 0 after 2 events]"], ended: true }),
    "monitor mon-3: 1 line: [monitor mon-3 exited with code 0 after 2 events]");
  const t = Object.create(Transcript.prototype);
  for (const name of ["finishPartial", "updateJumpPill", "dispatchAgentGroups", "resetConsecutive"]) {
    t[name] = () => {};
  }
  Object.assign(t, {
    undoCards: { clear() {}, setBusy() {} },
    pendingToolCalls: new Map(),
    agentGroups: new Map(),
    onFilesChanged: () => {},
  });
  t.pushNotice = (text, isError) => t.lines.push({ kind: "notice", text, isError });
  t.resetSession("s9");
  t.apply("monitor.event", data);
  check("monitor-tool: the item draws as one muted notice, never a message",
    t.lines.map((l) => [l.kind, l.text, l.isError]),
    [["notice", "monitor mon-3: 2 lines: BUILD FAILED", undefined]]);
}

// The stream follows by `seq`. An item at or below the last
// one handed on is a reconnect's overlap and is dropped; a
// `stream.lagged {from, to}` is answered by reading the gap from the paged
// log, handed on in order before any later frame.
{
  globalThis.location ??= { search: "" };
  globalThis.window ??= {};
  const { parseFrame, seqFollower } = await import("../ui/js/api.js");
  check("a frame's id is its seq", parseFrame('id: 12\nevent: text.delta\ndata: {"text":"a"}'),
    { type: "text.delta", data: { text: "a" }, seq: 12 });
  check("a lag frame has no seq", parseFrame('event: stream.lagged\ndata: {"from":3,"to":5}').seq, null);
  const seen = [];
  const reads = [];
  const follower = seqFollower("s1", (e) => seen.push([e.type, e.seq]), 2, async (from, to) => {
    reads.push([from, to]);
    return [3, 4, 5].map((seq) => ({ item: "text.delta", data: {}, seq }));
  });
  follower.push({ type: "text.delta", data: {}, seq: 2 });
  follower.push({ type: "stream.lagged", data: { from: 2, to: 5 }, seq: null });
  follower.push({ type: "text.delta", data: {}, seq: 5 });
  await follower.push({ type: "turn.done", data: {}, seq: 6 });
  check("the gap is read from the paged log", reads, [[2, 5]]);
  check("each item once, in order", seen, [["text.delta", 3], ["text.delta", 4], ["text.delta", 5], ["turn.done", 6]]);
  check("the follower resumes after the last seq", follower.last, 6);
}

// The words drawn for the new items.
{
  const items = await import("../ui/js/items.js");
  check("the version row names the commit", items.versionLabel({ version: "0.2.0", commit: "8e9a9b4" }), "0.2.0 (8e9a9b4)");
  check("a server with no commit shows its version", items.versionLabel({ version: "0.2.0" }), "0.2.0");
  check("no health, no version", items.versionLabel(null), null);
  const long = items.appendLive("a".repeat(items.LIVE_CAP), "bcd");
  check("live output keeps the newest 16 KiB", [long.length, long.slice(-3)], [items.LIVE_CAP, "bcd"]);
  check("error shapes", ["hook", "settings", "notice", "error"].map((k) =>
    items.errorShape(k === "hook" ? { hook: true } : k === "settings" ? { kind: "settings" } : k === "notice" ? { notice: true } : {})),
    ["hook", "settings", "notice", "error"]);
  check("trust decided, yes", items.trustDecidedText({ root: "C:/w/app", trusted: true }), "Trusted the project hooks in C:/w/app");
  check("trust decided, no", items.trustDecidedText({ root: "C:/w/app", trusted: false }), "Did not trust the project hooks in C:/w/app");
  check("trust rows", items.trustHookRows({ hooks: [{ event: "PreToolUse", matcher: "Bash", type: "command", command: "lint.sh", hash: "0123456789abcdef" }, { event: "Stop", type: "http", url: "http://x", hash: "ff" }] }),
    [{ event: "PreToolUse", matcher: "Bash", runs: "lint.sh", hash: "0123456789ab" }, { event: "Stop", matcher: "", runs: "http://x", hash: "ff" }]);
  check("agent headings", ["agent_wait", "mcp__omnix__agent_send", "agent_stop", "spawn_agent"].map(items.agentToolHeading),
    ["Wait for agent", "Message agent", "Stop agent", null]);
  const sum = (name, data) => items.agentResultSummary(name, data);
  check("a wait reads the reply's first line", sum("agent_wait", { content: { child_id: "k", text: "\nAll green.\nmore", timed_out: false, aborted: false } }), { text: "Agent replied: All green.", error: false });
  check("a wait that timed out", sum("agent_wait", { content: { text: null, timed_out: true } }).text, "Timed out waiting for the agent");
  check("a wait on a stopped child", sum("agent_wait", { content: { text: null, aborted: true } }).text, "Agent was stopped");
  check("a send", sum("agent_send", { content: { child_id: "k", queued: true } }).text, "Message queued");
  check("a stop", sum("agent_stop", { content: '{"child_id":"k","stopped":["k2","k"]}' }).text, "Stopped 2 agents");
  check("a refused send is an error", sum("agent_send", { is_error: true, content: "child agent k has no turn running, so it cannot take a message" }),
    { text: "Error: child agent k has no turn running, so it cannot take a message", error: true });
  check("a failed child", sum("agent_done", { is_error: true, content: { child_id: "k", error: "the child panicked" } }), { text: "Agent failed: the child panicked", error: true });
  check("a stopped child", sum("agent_done", { content: { child_id: "k", text: null, aborted: true } }).text, "Agent stopped");
  check("a plain hand back keeps its own line", sum("agent_done", { content: { child_id: "k", text: "done", aborted: false } }), null);
  check("another tool has no summary", sum("run_command", { content: "x" }), null);
}

// A refused settings file and a background notice are no
// failed turn; the pet keeps its state.
{
  const states = [];
  const saved = globalThis.document;
  globalThis.document = { dispatchEvent: (e) => states.push(e.detail.state) };
  const { StatusLine } = await import("../ui/js/status.js");
  const status = new StatusLine();
  status.apply("tool.call", { id: "c1", name: "run_command", input: {} });
  status.apply("error", { message: "refused .claude/settings.json", kind: "settings" });
  status.apply("error", { message: "removed GITHUB_TOKEN from the environment", notice: true });
  check("settings and notice errors leave the state", states.at(-1), "tool");
  status.apply("error", { message: "the provider failed" });
  check("a plain error is a failed turn", states.at(-1), "error");
  globalThis.document = saved;
}

// A core command typed in full runs as that command, a
// trailing space, an argument or a second line included; anything else is
// a message.
{
  const { coreSlashCommand } = await import("../ui/js/items.js");
  const names = ["clear", "model", "stop", "compact", "pr", "branch"];
  check("a bare /compact", coreSlashCommand("/compact", names), { name: "compact", args: "" });
  check("a trailing space", coreSlashCommand("/compact ", names), { name: "compact", args: "" });
  check("an argument", coreSlashCommand("  /Compact now please", names), { name: "compact", args: "now please" });
  check("a second line", coreSlashCommand("/compact\nkeep the plan", names), { name: "compact", args: "keep the plan" });
  check("a longer word is a message", coreSlashCommand("/compacted it", names), null);
  check("a plugin's name is not core", coreSlashCommand("/hello there", names), null);
  check("text before the slash is a message", coreSlashCommand("please /compact", names), null);
}

// A failed gap read is tried again with a growing pause,
// and nothing after the gap is handed on until it is read.
{
  const { seqFollower } = await import("../ui/js/api.js");
  const seen = [];
  const waits = [];
  let tries = 0;
  const follower = seqFollower(
    "s1",
    (e) => seen.push(e.seq),
    1,
    async (from, to) => {
      tries += 1;
      if (tries < 3) throw new Error("offline");
      return [2, 3].map((seq) => ({ item: "text.delta", data: {}, seq }));
    },
    async (ms) => {
      waits.push(ms);
      check("nothing after the gap is handed on while it is unread", [seen.length, follower.last], [0, 1]);
    },
  );
  // Each failed read logs why; the lines are kept here rather than printed.
  const logged = [];
  const realError = console.error;
  console.error = (...args) => logged.push(args.map(String).join(" "));
  try {
    follower.push({ type: "stream.lagged", data: { from: 1, to: 3 }, seq: null });
    await follower.push({ type: "turn.done", data: {}, seq: 4 });
    check("the gap read was retried with a growing pause", waits, [1000, 2000]);
    check("the gap, then the frame after it", seen, [2, 3, 4]);
    const stopping = seqFollower("s1", () => {}, 1, async () => { throw new Error("offline"); }, async () => {}, () => true);
    await stopping.push({ type: "stream.lagged", data: { from: 1, to: 3 }, seq: null });
    check("a closed stream stops retrying and keeps its place", stopping.last, 1);
  } finally {
    console.error = realError;
  }
  check("each failed gap read logs why", logged.length === 3 && logged.every((l) => l.startsWith("could not read the gap 1..3 of s1, retrying Error: offline")), true);
}

// In the app one listener for every
// session, a frame handed to its own session's follower by id; opening a
// session again replaces its follower, and closing it stops the app's
// follower too while the others keep theirs.
{
  const calls = [];
  const listeners = [];
  let handler = async (command, args) => (calls.push([command, args]), command === "events" ? { token: args.token, started: true } : null);
  let unlistened = 0;
  const savedTauri = globalThis.window.__TAURI__;
  globalThis.window.__TAURI__ = {
    event: { listen: async (name, fn) => (listeners.push([name, fn]), () => (unlistened += 1)) },
    core: { invoke: (command, args) => handler(command, args) },
  };
  const tauriApi = await import("../ui/js/api.js?tauri");
  const got = { s9: [], s8: [], first: [] };
  await tauriApi.openEvents("s9", (e) => got.first.push(e.seq), null, 4);
  const stop = new AbortController();
  await tauriApi.openEvents("s9", (e) => got.s9.push(e.seq), stop.signal, 7);
  await tauriApi.openEvents("s8", (e) => got.s8.push(e.seq), null, 0);
  const frames = listeners.filter(([name]) => name === "omnix://event");
  check("one listener for every session", frames.length, 1);
  const send = (session, seq) => frames[0][1]({ payload: { session, type: "text.delta", data: {}, seq } });
  send("s9", 8);
  send("s8", 1);
  send("s7", 1);
  await new Promise((r) => setTimeout(r, 0));
  check("a frame reaches its own session's newest follower alone", got, { s9: [8], s8: [1], first: [] });
  stop.abort();
  await new Promise((r) => setTimeout(r, 0));
  send("s9", 9);
  send("s8", 2);
  await new Promise((r) => setTimeout(r, 0));
  check("closing stops the app's follower and that session's frames",
    [calls.at(-1), got.s9, got.s8, unlistened],
    [["events_stop", { id: "s9", token: calls.filter((c) => c[0] === "events")[1][1].token }], [8], [1, 2], 0]);
  // A close before its start answered waits for the start's token.
  let answer;
  handler = async (command, args) => {
    calls.push([command, args]);
    return command === "events" ? new Promise((r) => (answer = r)) : null;
  };
  const early = new AbortController();
  const opening = tauriApi.openEvents("s5", () => {}, early.signal, 0);
  await new Promise((r) => setTimeout(r, 0));
  early.abort();
  await new Promise((r) => setTimeout(r, 0));
  const stopsBefore = calls.filter((c) => c[0] === "events_stop" && c[1].id === "s5").length;
  answer({ token: 41, started: true });
  await opening;
  await new Promise((r) => setTimeout(r, 0));
  check("a close waits for its start's token, then stops with it",
    [stopsBefore, calls.at(-1)], [0, ["events_stop", { id: "s5", token: 41 }]]);
  calls.splice(calls.findIndex((c) => c[1]?.id === "s5"));
  // A start the app ranks below the session's newest
  // token (the clock stepped back across a reload) starts again above it,
  // and the close stops with the token that runs.
  const far = 9_000_000_000_000_000;
  handler = async (command, args) => {
    calls.push([command, args]);
    if (command !== "events") return null;
    return args.token <= far ? { token: far, started: false } : { token: args.token, started: true };
  };
  const back = new AbortController();
  await tauriApi.openEvents("s3", () => {}, back.signal, 0);
  back.abort();
  await new Promise((r) => setTimeout(r, 0));
  const s3 = calls.filter((c) => c[1]?.id === "s3");
  check("a start ranked below the newest token starts again above it",
    [s3.length, s3[1][1].token > far, s3[2][0], s3[2][1].token === s3[1][1].token], [3, true, "events_stop", true]);
  // A start that fails holds nothing: frames for it reach nobody and the
  // next open starts again.
  handler = async (command, args) => {
    calls.push([command, args]);
    if (command === "events" && args.id === "s2") throw new Error("not ready");
    return command === "events" ? { token: args.token, started: true } : null;
  };
  const gotS2 = [];
  const failedOpen = await tauriApi.openEvents("s2", (e) => gotS2.push(e.seq), null, 0).then(() => "ok", (e) => e.message);
  frames[0][1]({ payload: { session: "s2", type: "text.delta", data: {}, seq: 1 } });
  await new Promise((r) => setTimeout(r, 0));
  check("a failed start rejects and holds no follower", [failedOpen, gotS2], ["not ready", []]);
  calls.splice(calls.findIndex((c) => c[1]?.id === "s3"));
  handler = async (command, args) => (calls.push([command, args]), command === "events" ? { token: args.token, started: true } : null);
  // Closed while the listener was being set up: no follower starts.
  const quick = new AbortController();
  const racing = tauriApi.openEvents("s4", () => {}, quick.signal, 0);
  quick.abort();
  await racing;
  check("a close during the listener's setup starts no follower", calls.filter((c) => c[1]?.id === "s4"), []);
  const tokens = calls.filter((c) => c[0] === "events").map((c) => c[1].token);
  check("each start's token rises", tokens.every((t, i) => i === 0 || t > tokens[i - 1]), true);
  check("each open names where it follows from", calls.filter((c) => c[0] === "events").map(({ 1: { token, ...rest } }) => rest),
    [{ id: "s9", after: 4 }, { id: "s9", after: 7 }, { id: "s8", after: 0 }]);
  globalThis.window.__TAURI__ = savedTauri;
}

// A `turn.done` held while a session opened that the
// replay already drew is not drawn again, yet still reaches `ended`, so a
// Stop's hand back runs for a turn that ended during the open; a held
// item the replay missed is handled, and an older one drawn is dropped.
{
  const { releaseHeld } = await import("../ui/js/api.js");
  const handled = [];
  const ended = [];
  releaseHeld(
    [
      { type: "text.delta", data: {}, seq: 4 },
      { type: "turn.done", data: { stop: { reason: "aborted" } }, seq: 5 },
      { type: "user", data: {}, seq: 6 },
      { type: "session.changed", data: {}, seq: null },
    ],
    5,
    (e) => handled.push(e.seq),
    (e) => ended.push([e.type, e.seq]),
  );
  check("a held item the replay missed is handled once", handled, [6, null]);
  check("a turn.done the replay drew still ends the turn", ended, [["turn.done", 5]]);
}

// The `/history` popup's store and order, the terminal's
// frecency.
{
  const h = await import("../ui/js/prompt-history.js");
  const mem = new Map();
  const storage = { getItem: (k) => mem.get(k) ?? null, setItem: (k, v) => mem.set(k, v) };
  const day = 86_400_000;
  h.rememberPrompt("cargo test", 0, storage);
  h.rememberPrompt("explain the router", 0, storage);
  h.rememberPrompt("   ", 1, storage);
  h.rememberPrompt("cargo test", day, storage);
  const rows = h.frecent(h.loadHistory(storage), day);
  check("history: a blank prompt is not kept", h.loadHistory(storage).length, 3);
  check("history: the often sent come first", rows.map((r) => r.text), ["cargo test", "explain the router"]);
  check("history: rows say how often", rows.map((r) => h.historyRow(r).note), ["sent 2 times", "sent once"]);
  check("history: ties go to the newer", h.frecent([{ text: "a", at: 1 }, { text: "b", at: 2 }], 2).map((r) => r.text), ["b", "a"]);
  check("history: a long prompt's row is its first line cut",
    h.historyRow({ text: `${"x".repeat(70)}
more`, uses: 1 }).label, `${"x".repeat(60)}…`);
  for (let i = 0; i < h.CAP + 5; i += 1) h.rememberPrompt(`p${i}`, i, storage);
  const kept = h.loadHistory(storage);
  check("history: at most CAP entries, the oldest gone", [kept.length, kept[0].text], [h.CAP, "p5"]);
  check("history: an unreadable store reads empty", h.loadHistory({ getItem: () => "{not json" }), []);
}

// Every command the terminal client knows is a desktop
// command too, so neither client sends a `/word` the other handles.
{
  const { readFileSync } = await import("node:fs");
  const tui = readFileSync(new URL("../../omnix/src/tui/slash.rs", import.meta.url), "utf8");
  const desk = readFileSync(new URL("../ui/js/composer.js", import.meta.url), "utf8");
  // A row rustfmt split puts its name on the line
  // after the `(`, so the name may follow any whitespace, newlines too.
  const tuiNames = [...tui.matchAll(/^\s*\(\s*"([a-z-]+)",\s*"/gm)].map((m) => m[1]);
  check("the split rows are read too", ["rewind", "copy", "mode"].every((n) => tuiNames.includes(n)), true);
  const deskNames = new Set([...desk.matchAll(/^\s*name: "([a-z-]+)",/gm)].map((m) => m[1]));
  check("the terminal has commands to compare", tuiNames.length > 8, true);
  check("each terminal command is a desktop command", tuiNames.filter((n) => !deskNames.has(n)), []);
}

// The model picker lists the route's candidates first, then
// every other catalog model of its providers grouped by provider, each row
// naming its window and price.
{
  globalThis.location ??= { search: "" };
  globalThis.window ??= {};
  const { pickerSections, modelMeta } = await import("../ui/js/composer.js");
  const sonnet = { provider: "claude_code", model: "claude-sonnet-5-5", alias: "sonnet", context_window: 1000000, efforts: ["low", "medium", "high", "xhigh", "max"], price: { input: 2, output: 10 } };
  const haiku = { provider: "claude_code", model: "claude-haiku-4-5", alias: "haiku", context_window: 200000, efforts: [], price: { input: 1, output: 5 } };
  const qwen = { provider: "local", model: "qwen3:8b", alias: null, context_window: null, efforts: [], price: null };
  const sections = pickerSections(
    [{ provider: "claude_code", model: "claude-sonnet-5-5", effort: "medium", efforts: ["low", "medium", "high", "xhigh", "max"] }],
    [sonnet, haiku, qwen],
  );
  check(
    "the picker lists the route's candidates first, then each provider's other models",
    sections.map((s) => [s.label, s.rows.map((r) => r.model)]),
    [["This route", ["claude-sonnet-5-5"]], ["Claude Code", ["claude-haiku-4-5"]], ["Local", ["qwen3:8b"]]],
  );
  check("a candidate takes its catalog entry's window and price", modelMeta(sections[0].rows[0]), "1M  $2/$10");
  check("a 200K window and a fractional window read short", [modelMeta(haiku), modelMeta({ context_window: 1050000 })], ["200K  $1/$5", "1.05M"]);
  check("a local model with no window or price shows nothing", modelMeta(qwen), "");
  check("a server sending no models lists the candidates alone", pickerSections([{ provider: "local", model: "m" }]).length, 1);
  // A route over the plan and the API key lists the same id under both
  // headings, and only the row of the picked provider is current.
  const { isCurrentPick } = await import("../ui/js/composer.js");
  const two = pickerSections(
    [{ provider: "claude_code", model: "claude-sonnet-5-5" }, { provider: "anthropic", model: "claude-sonnet-5-5" }],
    [
      { provider: "claude_code", model: "claude-opus-5-5", efforts: [], credits: false },
      { provider: "anthropic", model: "claude-opus-5-5", efforts: [], credits: false },
      { provider: "claude_code", model: "claude-fable-5-1", efforts: [], credits: true },
    ],
  );
  const rows = two.flatMap((s) => s.rows);
  const pick = { provider: "anthropic", model: "claude-opus-5-5" };
  check(
    "the current pick is marked by provider and model",
    rows.filter((r) => isCurrentPick(r, pick)).map((r) => r.provider),
    ["anthropic"],
  );
  check("each heading keeps its own provider", two.map((s) => s.label), ["This route", "Claude Code", "Anthropic API"]);
  const ds = pickerSections([{ provider: "deepseek", model: "deepseek-v4-pro" }], [
    { provider: "deepseek", model: "deepseek-v4-pro", context_window: 1000000, efforts: ["low", "high", "max"], price: { input: 0.66, output: 1.98 }, peak: { input: 1.32, output: 3.96 } },
    { provider: "deepseek", model: "deepseek-flash", context_window: 1000000, efforts: ["low", "high", "max"], price: { input: 0.15, output: 0.6 }, peak: { input: 0.3, output: 1.2 } },
  ]);
  check("DeepSeek's other models sit under a DeepSeek heading", ds.map((s) => [s.label, s.rows.map((r) => r.model)]), [["This route", ["deepseek-v4-pro"]], ["DeepSeek", ["deepseek-flash"]]]);
  check("a DeepSeek row names its off-peak and peak prices", modelMeta(ds[0].rows[0]), "1M  $0.66/$1.98 off-peak, $1.32/$3.96 peak");
  check("Fable on the plan carries the credits flag", rows.filter((r) => r.credits).map((r) => r.model), ["claude-fable-5-1"]);
}

// The words and shapes the Settings page draws, the
// Markdown a share copies, Back and Forward's history, and the permission
// chip on each route.
{
  globalThis.location ??= { search: "" };
  globalThis.window ??= {};
  const m = await import("../ui/js/settings-model.js");
  const key = (code, mods = {}) => ({ code, ctrlKey: false, altKey: false, shiftKey: false, metaKey: false, ...mods });
  check("a shortcut reads Ctrl+Shift+Space", m.shortcutFromEvent(key("Space", { ctrlKey: true, shiftKey: true })), "Ctrl+Shift+Space");
  check("a letter key drops its Key prefix", m.shortcutFromEvent(key("KeyD", { altKey: true })), "Alt+D");
  check("a function key alone is a shortcut", m.shortcutFromEvent(key("F9")), "F9");
  check("a plain letter is no shortcut", m.shortcutFromEvent(key("KeyD")), null);
  check("a modifier alone is no shortcut yet", m.shortcutFromEvent(key("ShiftLeft", { shiftKey: true })), null);

  // `omnix serve --settings <file>`'s level reads in words.
  check("the --settings level reads as the command line's", m.scopeName("flag"), "Command line");
  check("a CLI not set up says so", m.providerStatus({ kind: "plan", binary: null }), "Not set up");
  check("a logged out CLI says so", m.providerStatus({ kind: "plan", binary: "/c", logged_in: false, registered: true }), "Not logged in, routed");
  check("a missing key says so", m.providerStatus({ kind: "api", key: "missing", registered: false }), "Key missing, not routed");
  check("a key the server does not route yet says when it will",
    m.keyStoredText({ registered: false }), "Stored in the OS keyring. Omnix routes through it from its next start.");

  check("the dictation rows read the doctor", m.dictationRows({
    engine: "whisper_server", reachable: false,
    sidecar: { binary: true, build: "cpu", models: ["tiny.en"] }, last: { seconds: 0.4, at: "t" },
  }), [["Engine", "Whisper server"], ["Endpoint", "not reachable"],
       ["whisper.cpp sidecar", "installed (cpu), models tiny.en"], ["Last transcription", "0.40 s at t"]]);
  check("no engine reads Off and n/a", m.dictationRows({ engine: "none", reachable: null, sidecar: { binary: false } }).slice(0, 3),
    [["Engine", "Off"], ["Endpoint", "n/a"], ["whisper.cpp sidecar", "not installed"]]);

  check("a level's permissions read as rows", m.permissionRows({ permissions: { deny: ["Bash(rm:*)"], allow: [] } }), [
    ["Default mode", "not set"], ["Allow", "none"], ["Ask", "none"], ["Deny", "Bash(rm:*)"], ["Additional directories", "none"],
  ]);
  const hooks = [{ event: "Stop", type: "command", command: "x" }];
  check("untrusted project hooks are held", m.hookState({ scope: "project", hooks, runs: false }, {}), "held until trusted");
  check("disabled hooks say why", m.hookState({ scope: "user", hooks, runs: false }, { disable_all_hooks: true }), "off, every hook is disabled");
  check("a running level runs", m.hookState({ scope: "user", hooks, runs: true }, {}), "run");
  check("a hook row names its event and matcher", m.hookRow({ event: "PreToolUse", matcher: "Bash", command: "g.sh" }), ["PreToolUse Bash", "g.sh"]);

  const table = m.usageTable([
    { id: "a", capability: "triage", model: "m", tokens: 10, cost_usd: 0.01 },
    { id: "b", title: "Dear", model: "m", tokens: 5, cost_usd: 0.5 },
  ]);
  check("usage rows go dearest first", table.rows.map((r) => r.title), ["Dear", "triage"]);
  check("usage totals the cost", m.costText(table.total), "$0.5100");
  check("a trust date reads as a day", m.trustedAt(1790000000), "2026-09-21");
  const doc = ["# Title", "", "one wrapped", "paragraph", "", "- an item", "  wrapped", "- next", "", "```", "kept", "lines", "```"].join("\n");
  check("a wrapped doc reads as whole paragraphs and items, fences kept", m.unwrapMarkdown(doc),
    ["# Title", "", "one wrapped paragraph", "", "- an item wrapped", "- next", "", "```", "kept", "lines", "```"].join("\n"));
}

{
  const { transcriptMarkdown, exportName } = await import("../ui/js/share.js");
  const md = transcriptMarkdown([
    { item: "user", data: { text: "Fix it" } },
    { item: "text.delta", data: { text: "Fi" } },
    { item: "tool.call", data: { name: "run_command", input: { command: "cargo test" } } },
    { item: "tool.call", data: { name: "apply_patch", input: {} } },
    { item: "assistant", data: { content: [{ type: "tool_use" }, { type: "text", text: "Fixed." }] } },
    { item: "usage", data: { input: 1 } },
  ], "Fix the build");
  check("the Markdown keeps the turn's words and calls in order", md,
    "# Fix the build\n\n## You\n\nFix it\n\n**run_command** `cargo test`\n\n**apply_patch**\n\n## Omnix\n\nFixed.\n");
  const fenced = transcriptMarkdown([{ item: "tool.call", data: { name: "run_command", input: { command: "a\n```\nb" } } }], "t");
  check("a multi line command gets a fence its backticks cannot close", fenced.includes("````\na\n```\nb\n````"), true);
  const results = transcriptMarkdown([
    { item: "tool.call", data: { name: "run_command", input: { command: "ls" } } },
    { item: "tool.delta", data: { id: "c1", text: "a\nb\n" } },
    { item: "tool.result", data: { id: "c1", content: { exit_code: 0, stdout: "a\nb\nc\nd\ne\n", stderr: "" } } },
    { item: "tool.call", data: { name: "read_file", input: { path: "x.rs" } } },
    { item: "tool.result", data: { id: "c2", content: "fn x() {}" } },
    { item: "tool.call", data: { name: "run_command", input: { command: "false" } } },
    { item: "tool.result", data: { id: "c3", is_error: true, content: "" } },
  ], "t");
  check("a result reads as its first lines, the delta left to it, a failure named", results,
    "# t\n\n**run_command** `ls`\n\nresult:\n\n```\na\nb\nc\n```\n\n… 2 more lines\n\n**read_file** `x.rs`\n\nresult: fn x() {}\n\n**run_command** `false`\n\nresult (failed): no output\n");
  check("the export is named after the title", exportName("Fix the build!", "s1"), "fix-the-build.md");
  check("an untitled export is named after the session", exportName("", "s1"), "omnix-s1.md");
}

{
  const { SessionHistory } = await import("../ui/js/history.js");
  const h = new SessionHistory();
  h.visit("a");
  h.visit("b");
  h.visit("c");
  check("back steps to the session before", [h.back(), h.back(), h.canBack], ["b", "a", false]);
  check("forward steps again", [h.forward(), h.canForward], ["b", true]);
  h.visit("d");
  check("a new open drops what lay ahead", [h.canForward, h.stack], [false, ["a", "b", "d"]]);
  h.visit("d");
  check("opening the same session again adds no step", h.stack, ["a", "b", "d"]);
  h.drop("b");
  check("a deleted session leaves the history", [h.stack, h.at], [["a", "d"], 1]);
  const g = new SessionHistory();
  ["a", "b", "a", "c"].forEach((id) => g.visit(id));
  g.back();
  g.drop("b");
  check("a drop that leaves a repeat side by side keeps one", [g.stack, g.stack[g.at]], [["a", "c"], "a"]);
}

{
  globalThis.location ??= { search: "" };
  globalThis.window ??= {};
  const { permissionChip } = await import("../ui/js/composer.js");
  check("the chip picks a mode on the claude_code route", permissionChip("claude_code", "plan").disabled, false);
  check("the chip reads the mode on an API route", permissionChip("anthropic", "acceptEdits").disabled, false);
  // The codex route takes the mapped modes, Auto is
  // Codex's own reviewer, and no mode there can ask.
  check("auto-mode-ui: the chip on codex offers the modes",
    ["default", "auto", "acceptEdits", "plan", "bypassPermissions"].map((m) => [permissionChip("codex", m).label, permissionChip("codex", m).disabled]),
    [["Ask", false], ["Auto (Codex)", false], ["Edits", false], ["Plan", false], ["Bypass", false]]);
  check("auto-mode-ui: the codex chip says what each mode does there",
    ["default", "auto", "acceptEdits", "bypassPermissions"].map((m) => permissionChip("codex", m).title),
    [
      "Ask: Codex runs read only and nothing can approve a way out. Choose the mode for the next turn",
      "Auto (Codex): Codex's own reviewer approves or denies each step out of the workspace-write sandbox. Choose the mode for the next turn",
      "Edits: Codex writes in the folder, temp folders and any extra writable roots its config names, and nothing can approve a way out. Choose the mode for the next turn",
      "Bypass: Codex runs with no sandbox, only when this session's sandbox is unconfined. Choose the mode for the next turn",
    ]);
}

// The chip names every mode in Claude Code's
// words, and the picker offers the five in its order, each row titled.
{
  globalThis.location ??= { search: "" };
  globalThis.window ??= {};
  const { El } = await import("./fake_dom.mjs");
  // The picker focuses `.mode-picker-row.selected` a microtask later: two
  // classes joined, which this extension matches as each one present.
  class Row extends El {
    matches(sel) {
      const m = /^\.([\w-]+)\.([\w-]+)$/.exec(sel);
      return m ? this.classList.contains(m[1]) && this.classList.contains(m[2]) : super.matches(sel);
    }
    focus() {}
  }
  const saved = globalThis.document;
  globalThis.document = {
    createElement: (tag) => new Row(tag),
    createElementNS: (_, tag) => new Row(tag),
    addEventListener() {},
    removeEventListener() {},
    activeElement: null,
  };
  const { permissionChip, buildModePicker } = await import("../ui/js/composer.js");
  check("auto-mode-ui: the chip's label per mode",
    ["default", "auto", "acceptEdits", "plan", "dontAsk", "bypassPermissions"].map((m) => permissionChip("claude_code", m).label),
    ["Ask", "Auto", "Edits", "Plan", "Don't ask", "Bypass"]);
  check("auto-mode-ui: the chip's title explains the mode it shows",
    permissionChip("claude_code", "auto").title, "Auto: Claude Code's classifier decides, risky calls still ask. Choose the mode for the next turn");
  let picked = null;
  const picker = buildModePicker("auto", (m) => (picked = m));
  const rows = picker.querySelectorAll("button");
  check("auto-mode-ui: the picker's rows in order, each with its words",
    rows.map((r) => [r.dataset.mode, r.querySelector(".mode-picker-label").textContent, r.querySelector(".mode-picker-desc").textContent]),
    [
      ["default", "Ask", "Asks before edits and commands, reads never ask"],
      ["auto", "Auto", "Claude Code's classifier decides, risky calls still ask"],
      ["acceptEdits", "Accept edits", "File edits run unasked, commands still ask"],
      ["plan", "Plan", "Reads and plans, changes nothing"],
      ["bypassPermissions", "Bypass permissions", "nothing asks, nothing is checked"],
    ]);
  check("auto-mode-ui: each row's title is its words", rows.map((r) => r.title === r.querySelector(".mode-picker-desc").textContent), [true, true, true, true, true]);
  check("auto-mode-ui: the session's remembered auto is the marked row",
    rows.map((r) => r.getAttribute("aria-checked")), ["false", "true", "false", "false", "false"]);
  await rows[4].click();
  check("auto-mode-ui: a pick sends the mode's own value", picked, "bypassPermissions");
  // On the codex route the rows say what each mode does there, the chip's
  // words, never Claude Code's classifier.
  const codexRows = buildModePicker("auto", () => {}, "codex").querySelectorAll("button");
  check("auto-mode-ui: the codex picker's rows in Codex's terms",
    codexRows.map((r) => [r.dataset.mode, r.querySelector(".mode-picker-desc").textContent, r.title === r.querySelector(".mode-picker-desc").textContent]),
    [
      ["default", "Codex runs read only and nothing can approve a way out", true],
      ["auto", "Codex's own reviewer approves or denies each step out of the workspace-write sandbox", true],
      ["acceptEdits", "Codex writes in the folder, temp folders and any extra writable roots its config names, and nothing can approve a way out", true],
      ["plan", "Codex runs read only and nothing can approve a way out", true],
      ["bypassPermissions", "Codex runs with no sandbox, only when this session's sandbox is unconfined", true],
    ]);
  await Promise.resolve();
  globalThis.document = saved;
}

// Settings > General's default mode lists the
// picker's five in the same words, marks the session's own, and says what
// a refused settings file does to Auto.
{
  globalThis.location ??= { search: "" };
  globalThis.window ??= {};
  const { defaultModeView } = await import("../ui/js/settings.js");
  const { MODES } = await import("../ui/js/composer.js");
  const view = defaultModeView("auto", { mode: "auto", errors: [] });
  check("auto-mode-ui: General lists the picker's modes in its words",
    view.rows.map((r) => [r.value, r.label, r.desc]), MODES.map((m) => [m.value, m.label, m.desc]));
  check("auto-mode-ui: General marks the session's mode", view.rows.filter((r) => r.current).map((r) => r.value), ["auto"]);
  check("auto-mode-ui: General says what a refused file does on each route",
    view.lines.includes("A refused settings file runs every mode as Ask on Omnix's own loop and as Don't ask on the claude_code route, Auto included; disableAutoMode runs Auto as Ask."), true);
  check("auto-mode-ui: General says disableBypassPermissionsMode runs Bypass as Ask",
    view.lines.includes("disableBypassPermissionsMode in any settings file runs Bypass permissions as Ask."), true);
  check("auto-mode-ui: no refused file, no warning", view.warn, null);
  const refused = defaultModeView("default", { mode: "default", errors: ["C:/w/.claude/settings.json: expected a value"] });
  check("auto-mode-ui: a refused file in this folder is named, Auto included",
    refused.warn, "A settings file is refused, so every mode here runs as Ask (Don't ask on the claude_code route), Auto included: C:/w/.claude/settings.json: expected a value");
  const dont = defaultModeView("dontAsk", null);
  check("auto-mode-ui: a session in dontAsk marks no row and says so",
    [dont.rows.some((r) => r.current), dont.lines[0]],
    [false, "This session runs Don't ask, which a settings file set: nothing asks, anything not allowed is refused."]);
}

// An `auto.decision` is a muted line under its
// call's card in the contract's words, the error tone for a deny, and an
// ask's reason rides to the approval card that follows, above its buttons.
{
  const { autoDecisionText } = await import("../ui/js/transcript.js");
  check("auto-mode-ui: allowed with a model and a reason",
    autoDecisionText({ verdict: "allow", model: "claude-haiku-4-5", reason: "reads the repo" }),
    { text: "Auto: allowed (claude-haiku-4-5): reads the repo", error: false });
  check("auto-mode-ui: asked with no model",
    autoDecisionText({ verdict: "ask", model: null, reason: "a push always asks" }),
    { text: "Auto: asked: a push always asks", error: false });
  check("auto-mode-ui: denied in the error tone",
    autoDecisionText({ verdict: "deny", model: "gpt-6-luna", reason: "deletes the home folder" }),
    { text: "Auto: denied (gpt-6-luna): deletes the home folder", error: true });

  const { streamDom } = await import("./perf_fixtures.mjs");
  const dom = streamDom();
  const { Transcript } = await import("../ui/js/transcript.js");
  const t = dom.transcript(Transcript);
  t.apply("tool.call", { id: "c1", name: "run_command", input: { command: "git push" } });
  t.apply("auto.decision", { call_id: "c1", verdict: "deny", reason: "pushes to a remote", model: "claude-haiku-4-5" });
  const card = t.cardsById.get("c1");
  const lines = card.querySelectorAll(".tool-card-auto");
  check("auto-mode-ui: one line on the call's own card",
    lines.map((l) => [l.textContent, l.classList.contains("is-error")]),
    [["Auto: denied (claude-haiku-4-5): pushes to a remote", true]]);
  check("auto-mode-ui: the line sits above the call's result",
    card.children.indexOf(lines[0]) < card.children.indexOf(t.pendingToolCalls.get("c1").resultWrap), true);
  t.apply("tool.call", { id: "c2", name: "run_command", input: { command: "git push" } });
  t.apply("auto.decision", { call_id: "c2", verdict: "ask", reason: "a push always asks", model: null });
  const parked = { tool_call_id: "c2", name: "run_command", input: { command: "git push" } };
  t.apply("approval.needed", parked);
  check("auto-mode-ui: an ask's reason rides on the approval it parked", parked.auto_reason, "a push always asks");
  // The open calls' ticking timers stop here, or node never exits.
  for (const state of t.pendingToolCalls.values()) clearInterval(state.tickHandle);
  dom.restore();

  const { El } = await import("./fake_dom.mjs");
  class Btn extends El {
    focus() {}
    after(el) {
      const parent = this.parentNode;
      const at = parent.children.indexOf(this);
      parent.insertBefore(el, parent.children[at + 1] ?? null);
    }
    set innerHTML(html) {
      if (html === "") this.replaceChildren();
      else this.raw = html;
    }
  }
  const saved = globalThis.document;
  globalThis.document = {
    createElement: (tag) => new Btn(tag),
    createElementNS: (_, tag) => new Btn(tag),
    addEventListener() {},
    removeEventListener() {},
    activeElement: null,
  };
  const make = (tag, cls, kids = []) => {
    const el = new Btn(tag);
    el.className = cls;
    el.append(...kids);
    return el;
  };
  const actions = make("div", "actions", [make("button", "allow"), make("button", "allow-session"), make("button", "deny")]);
  const cardEl = make("div", "", [make("div", "title"), make("div", "body"), actions]);
  const { ApprovalCard } = await import("../ui/js/approval.js");
  const approval = new ApprovalCard(cardEl);
  approval.show("s1", "t1", { ...parked, approval_id: "a1" }, "C:/w");
  const auto = cardEl.querySelector(".approval-auto");
  check("auto-mode-ui: the card shows the classifier's reason right above its buttons",
    [auto?.textContent, cardEl.children.indexOf(auto) === cardEl.children.indexOf(actions) - 1],
    ["Auto: a push always asks", true]);
  approval.show("s1", "t1", { tool_call_id: "c3", name: "run_command", input: { command: "ls" } }, "C:/w");
  check("auto-mode-ui: a park auto never judged shows no auto line", cardEl.querySelector(".approval-auto"), null);
  // A trust card after an auto ask, or the card hidden, keeps no stale line.
  approval.show("s1", "t1", { ...parked, approval_id: "a2" }, "C:/w");
  approval.show("s1", "t1", { tool_call_id: "trust", name: "trust", kind: "trust", input: { root: "C:/w", hooks: [] } }, "C:/w");
  check("auto-mode-ui: a trust card after an auto ask shows no auto line", !!cardEl.querySelector(".approval-auto"), false);
  // The usage guard's card shows the server's reason (at `data.reason`,
  // not in the input) and offers no "for the session": nothing about it is
  // remembered.
  approval.show("s1", "t1", {
    tool_call_id: "guard-1", name: "guard", kind: "guard",
    input: { provider: "claude_code", window: "five_hour", from: 10, to: 60, tokens_in_window: null },
    reason: "quota moved 50 points while this run's tokens not known yet; continue?",
  }, "C:/w");
  check("a guard card shows the server's reason",
    cardEl.querySelector(".approval-reason")?.textContent,
    "Reason: quota moved 50 points while this run's tokens not known yet; continue?");
  check("a guard card hides the session option", approval.allowSessionBtn.hidden, true);
  check("a guard card is not titled Allow guard", cardEl.querySelector(".title").textContent, "Go on?");
  check("a guard card's No takes no note", approval.denyBtn.textContent.includes("2. No (n)"), true);
  for (const [name, percent, reason] of [
    ["hold", 85, "claude_code's five_hour window is at 85 percent; start this turn?"],
    ["refuse", 97, "claude_code's seven_day window is at 97 percent, past the 95 percent line; start this turn anyway?"],
  ]) {
    approval.show("s1", "t1", {
      tool_call_id: `guard-${name}`, name: "guard", kind: "guard",
      input: { provider: "claude_code", window: "five_hour", percent, hold: true }, reason,
    }, "C:/w");
    check(`the ${name} card shows its reason`, cardEl.querySelector(".approval-reason")?.textContent, `Reason: ${reason}`);
    check(`the ${name} card hides the session option`, approval.allowSessionBtn.hidden, true);
  }
  approval.show("s1", "t1", { ...parked, approval_id: "a3" }, "C:/w");
  check("a tool card after a guard offers the session option again", approval.allowSessionBtn.hidden, false);
  globalThis.document.querySelector = () => null;
  approval.hide();
  check("auto-mode-ui: hiding the card drops its auto line", !!cardEl.querySelector(".approval-auto"), false);
  globalThis.document = saved;
}

// The per run key. The app's own
// module takes the key as it loads, before any bundle; a call to a keyed
// command without it is refused, a later ask gets nothing, and replacing
// the global `invoke` later never sees the app's own calls. This is no
// fence against a bundle (a wrapped `window.fetch` sees the key, and
// unkeyed commands run commands; docs/omnix-desktop.md). The fake
// `invoke` below plays `src/desk.rs`'s `Gate` (key handed once, fenced
// commands refused without it, quit refused without its click's nonce),
// whose own rule the Rust tests pin.
{
  const KEY = "k-fence-1";
  const FENCED = new Set(["settings_request", "set_desktop_settings", "terminal_input", "quit", "quit_nonce"]);
  let handed = false;
  let nonce = null;
  const calls = [];
  const gate = async (command, args = {}) => {
    calls.push([command, args]);
    if (command === "app_key") {
      if (handed) return null;
      handed = true;
      return KEY;
    }
    if (FENCED.has(command) && args.appKey !== KEY) {
      throw new Error("refused: this command takes the app's own key, which a plugin never holds");
    }
    if (command === "quit_nonce") return (nonce = "n-1");
    if (command === "quit") {
      const ok = args.nonce === nonce;
      nonce = null;
      if (!ok) throw new Error("refused: quit needs the nonce its own click minted");
      return null;
    }
    return { ok: true };
  };
  const savedTauri = globalThis.window.__TAURI__;
  globalThis.window.__TAURI__ = { event: { listen: async () => () => {} }, core: { invoke: gate } };
  const appApi = await import("../ui/js/api.js?fence");

  await appApi.doctor();
  const own = calls.find((c) => c[0] === "settings_request");
  check("the app's own settings call carries the key", own[1].appKey, KEY);

  // A bundle runs after: it reaches only the global.
  const bundle = window.__TAURI__.core.invoke;
  check("a bundle asking for the key gets nothing", await bundle("app_key"), null);
  for (const command of ["settings_request", "quit", "terminal_input", "set_desktop_settings"]) {
    const refused = await bundle(command, { method: "POST", path: "/setup/key", body: { provider: "openai", key: "x" } })
      .then(() => "ran", (e) => e.message);
    check(`a bundle calling ${command} is refused`, refused.startsWith("refused"), true);
  }
  const seen = [];
  window.__TAURI__.core.invoke = async (command, args) => (seen.push([command, args]), gate(command, args));
  await appApi.doctor();
  check("a bundle replacing the global never sees the app's calls or key", seen, []);
  const exposed = [...Object.values(appApi), ...Object.values(window), ...Object.values(window.__TAURI__)]
    .some((v) => v === KEY);
  check("no export or global holds the key", exposed, false);

  calls.length = 0;
  check("a script's quit with no user gesture does nothing", await appApi.quitApp({ isTrusted: false }), false);
  check("nor with no event at all", await appApi.quitApp(), false);
  check("so it called nothing", calls, []);
  check("a click's quit mints its nonce and quits", await appApi.quitApp({ isTrusted: true }), true);
  check("the quit carried the key and that nonce", calls.map((c) => [c[0], c[1].appKey, c[1].nonce ?? null]),
    [["quit_nonce", KEY, null], ["quit", KEY, "n-1"]]);
  globalThis.window.__TAURI__ = savedTauri;
}

// The rail mark (assets/rail.svg) in its four homes,
// the title bar, the account row, the sessions list's empty state and the
// About page, drawn into a fake document; a vendor's mark never sits in the
// account row.
{
  const { El } = await import("./fake_dom.mjs");
  const { readFileSync } = await import("node:fs");
  class Node extends El {
    set innerHTML(html) {
      if (html === "") this.replaceChildren();
      else this.raw = html;
    }
  }
  const saved = globalThis.document;
  globalThis.window ??= {};
  globalThis.location ??= { search: "" };
  globalThis.document = {
    createElement: (tag) => new Node(tag),
    createElementNS: (_, tag) => new Node(tag),
    addEventListener() {},
    removeEventListener() {},
    activeElement: null,
  };
  const { RAIL_PARTS, railMark } = await import("../ui/js/marks.js");
  const parts = (svg) => svg.children.map((c) => [c.tag, c.attrs]);

  const file = readFileSync(new URL("../../../assets/rail.svg", import.meta.url), "utf8");
  const fromFile = [...file.matchAll(/<(path|circle) ([^>]*?)\/>/g)].map(([, tag, body]) => [
    tag,
    Object.fromEntries([...body.matchAll(/([\w-]+)="([^"]*)"/g)].map(([, k, v]) => [k, v])),
  ]);
  check("brand-mark: the inlined rail is assets/rail.svg's own parts", RAIL_PARTS, fromFile);
  const { CLAUDE_PATH, ANTHROPIC_PATH, OPENAI_GLYPH, providerMark } = await import("../ui/js/marks.js");
  const brandPath = (name) =>
    readFileSync(new URL(`../../../assets/brands/${name}.svg`, import.meta.url), "utf8").match(/ d="([^"]+)"/)[1];
  check("provider-mark: the inlined vendor paths are assets/brands' own",
    [CLAUDE_PATH, ANTHROPIC_PATH], [brandPath("claude"), brandPath("anthropic")]);
  check("provider-mark: an OpenAI model gets Omnix's own ring, a local one nothing",
    [providerMark("openai", "gpt-5"), providerMark("codex", ""), providerMark(null, "gpt-5"), providerMark("local", "gpt-oss")],
    [OPENAI_GLYPH, OPENAI_GLYPH, OPENAI_GLYPH, null]);
  const named = railMark(16, "Omnix");
  check("brand-mark: a named mark is a 16 px image called Omnix in currentColor",
    [named.attrs.width, named.attrs.viewBox, named.attrs.role, named.attrs["aria-label"], named.attrs.stroke, named.attrs["aria-hidden"]],
    ["16", "0 0 32 32", "img", "Omnix", "currentColor", undefined]);
  check("brand-mark: an unnamed mark is hidden from a screen reader", railMark(14).attrs["aria-hidden"], "true");
  const widths = (size) => railMark(size).children.map((c) => c.attrs["stroke-width"] ?? null);
  check("brand-mark: at 16 px a skipped tine widens to one device pixel, the solid line stays",
    widths(16), ["2.5", "2", null, "2", null, "2.5"]);
  check("brand-mark: at 32 px every stroke is the file's own", widths(32), ["2.5", "1.25", null, "1.25", null, "2.5"]);

  const { TitleBar } = await import("../ui/js/titlebar.js");
  const bar = new TitleBar(new Node("div"));
  const first = bar.el.children[0];
  check("brand-mark: the title bar opens with the mark, before the toggle and the menus",
    [first.className, first.children[0].attrs["aria-label"], first.children[0].attrs.width, bar.el.children.map((c) => c.className || c.attrs["aria-label"])],
    ["titlebar-mark", "Omnix", "16", ["titlebar-mark", "Toggle sidebar", "Back", "Forward", "titlebar-sep", "titlebar-menu"]]);
  check("brand-mark: the title bar's mark is the rail", parts(first.children[0]), parts(railMark(16)));

  const { Sidebar } = await import("../ui/js/sidebar.js");
  const side = Object.create(Sidebar.prototype);
  Object.assign(side, { cb: {}, account: { providers: [{ id: "claude_code", kind: "plan", plan: "max", logged_in: true }] } });
  const foot = side.renderFooter();
  const avatar = foot.querySelector(".avatar");
  check("brand-mark: the account row's avatar holds the rail, no vendor mark",
    [avatar.children.map((c) => c.className), foot.querySelectorAll(".provider-mark").length],
    [["rail-mark"], 0]);
  check("brand-mark: the plan stays as text beside Omnix", foot.querySelector(".footer-text").textContent, "Omnix · Max");

  Object.assign(side, { lastRows: [], loaded: true, expanded: new Set(), searchQuery: new Map(), filterState: new Map() });
  const empty = side.renderProjects().querySelector(".sessions-empty");
  check("brand-mark: the empty sessions list carries the rail and one line",
    [empty?.children[0].className, empty?.textContent], ["rail-mark", "No sessions yet"]);
  side.loaded = false;
  check("brand-mark: no empty state before the list has answered", side.renderProjects().querySelector(".sessions-empty"), null);

  const { aboutHead } = await import("../ui/js/settings-panes.js");
  const head = aboutHead({ version: "0.2.0", commit: "abc1234" });
  check("brand-mark: About opens with the mark, the name, the version and the commit",
    head.children.map((c) => [c.className, c.textContent]),
    [["rail-mark", ""], ["about-name", "Omnix"], ["about-line", "Version 0.2.0"], ["about-line", "Commit abc1234"]]);
  check("brand-mark: About before the server answers names no commit",
    aboutHead(null).children.map((c) => c.textContent).slice(1), ["Omnix", "Version: the server has not answered yet"]);
  globalThis.document = saved;
}

// 2000 deltas of a 40 KB markdown reply parse
// once per animation frame, never once per delta, each frame reads only
// the tail after the last finished block, an open fence stays plain until
// it closes, and the finished reply is the one-shot render node for node.
{
  const { streamDom, markdownReply } = await import("./perf_fixtures.mjs");
  const dom = streamDom();
  const { Transcript, parseMarkdownBlocks, renderMarkdownBlock, markdownScans } = await import("../ui/js/transcript.js");
  const reply = markdownReply(40_000);
  const t = dom.transcript(Transcript);
  const calls0 = markdownScans.calls;
  const lines0 = markdownScans.lines;
  const cut = (i) => Math.round((i * reply.length) / 2000);
  let deltas = 0;
  let frames = 0;
  let plainWhileOpen = 0;
  for (let i = 0; i < 2000; i += 1) {
    t.apply("text.delta", { text: reply.slice(cut(i), cut(i + 1)) });
    deltas += 1;
    if (deltas % 20 === 0) {
      frames += dom.frame();
      const open = t.partialTailEls.at(-1)?.querySelector?.("code");
      if (open && /```[^\n]*\n[^`]*$/.test(t.partialText) && open.raw === undefined) plainWhileOpen += 1;
    }
  }
  frames += dom.frame();
  const lastFrameEls = t.partialEl;
  t.apply("turn.done", {});
  const totalLines = reply.split("\n").length;
  check("ui-stream: 2000 deltas", deltas, 2000);
  check("ui-stream: parses are bounded by frames, not deltas",
    markdownScans.calls - calls0 <= frames + 1, true);
  check("ui-stream: each frame reads the tail, not the whole reply",
    markdownScans.lines - lines0 < totalLines * 4, true);
  check("ui-stream: an open fence is drawn plain until it closes", plainWhileOpen > 0, true);
  const oneShot = parseMarkdownBlocks(reply).map((b) => dom.ser(renderMarkdownBlock(b)));
  check("ui-stream: the finished reply is the one-shot render",
    JSON.stringify(lastFrameEls.children.map(dom.ser)) === JSON.stringify(oneShot), true);
  check("ui-stream: scrolls coalesce to one pending frame", dom.maxQueued <= 2, true);

  // A hidden window buffers and draws nothing; showing it draws once.
  dom.setHidden(true);
  const hiddenCalls = markdownScans.calls;
  for (let i = 0; i < 500; i += 1) t.apply("text.delta", { text: "word " });
  dom.frame();
  check("ui-stream: a hidden window parses nothing per token", markdownScans.calls - hiddenCalls, 0);
  dom.setHidden(false);
  dom.frame();
  check("ui-stream: showing it draws the buffer once",
    [markdownScans.calls - hiddenCalls, t.partialEl.children.map((c) => c.raw.length)], [1, [2500]]);
  t.finishPartial();

  // Plain prose mid paragraph is the fast path: a text node, no parse,
  // and the finished reply still the one-shot render.
  t.apply("text.delta", { text: "Plain words" });
  dom.frame();
  const plainCalls = markdownScans.calls;
  for (let i = 0; i < 50; i += 1) {
    t.apply("text.delta", { text: " and more" });
    dom.frame();
  }
  check("ui-stream: plain prose appends without a parse", markdownScans.calls - plainCalls, 0);
  const plainEl = t.partialEl;
  t.finishPartial();
  check("ui-stream: the fast path's reply ends as the one-shot render",
    JSON.stringify(plainEl.children.map(dom.ser)),
    JSON.stringify(parseMarkdownBlocks(`Plain words${" and more".repeat(50)}`).map((b) => dom.ser(renderMarkdownBlock(b)))));

  // A digit at a line's start may open a list once the next chunk lands:
  // never the fast path there.
  t.apply("text.delta", { text: "Intro\n2" });
  dom.frame();
  t.apply("text.delta", { text: ". Step" });
  dom.frame();
  check("ui-stream: a list number split across chunks draws a list", t.partialEl.children.map((c) => c.tag), ["p", "ol"]);
  t.finishPartial();

  // The adaptive gap: a render that costs tens of ms waits three times that
  // before the next, and no burst pushes a flush past 250 ms.
  dom.state.costPerElement = 5;
  t.apply("text.delta", { text: "# head\n" });
  dom.frame();
  const slowCalls = markdownScans.calls;
  for (let i = 0; i < 30; i += 1) {
    t.apply("text.delta", { text: `- item ${i}\n` });
    dom.frame();
  }
  const slow = markdownScans.calls - slowCalls;
  check("ui-stream: a slow render paints less often, never stops", [slow >= 1, slow < 15], [true, true]);
  dom.state.costPerElement = 0;
  t.finishPartial();
  dom.restore();
}

// Ten `session.changed` rows of unrelated
// sessions leave every Background tasks card the same node, the hidden
// Done list unbuilt, and one ticker for all the running cards.
{
  const { streamDom, rightcolRows, cardColumn } = await import("./perf_fixtures.mjs");
  const dom = streamDom();
  globalThis.CSS ??= { escape: (s) => s };
  const { RightColumn } = await import("../ui/js/rightcol.js");
  const { col, timers, restore } = cardColumn(RightColumn);
  col.setSessions(rightcolRows(0), "a");
  const first = [...col.bgListEl.children];
  const made = dom.created;
  for (let i = 1; i <= 10; i += 1) col.setSessions(rightcolRows(i), "a");
  check("ui-stream: three running cards", first.length, 3);
  check("ui-stream: unrelated rows keep every card node",
    col.bgListEl.children.every((c, i) => c === first[i]) && col.bgListEl.children.length === 3, true);
  check("ui-stream: and make no element", dom.created - made, 0);
  check("ui-stream: the hidden Done list is not built", col.bgDoneListEl.children.length, 0);
  check("ui-stream: one ticker for every running card", timers.size, 1);
  col.doneVisible = true;
  col.renderCards();
  check("ui-stream: opening Done builds it", col.bgDoneListEl.children.length, 20);
  const rows = rightcolRows(11);
  rows[1] = { ...rows[1], tool_calls: 3 };
  col.setSessions(rows, "a");
  check("ui-stream: a changed card alone is redrawn",
    [col.bgListEl.children[0] !== first[0], col.bgListEl.children[1] === first[1]], [true, true]);
  // A reorder moves the cards it must, the same nodes; a
  // Stop that fails draws its card again with the button live.
  const kept = [...col.bgListEl.children];
  col.setSessions([rows[0], rows[3], rows[2], rows[1], ...rows.slice(4)], "a");
  check("ui-stream: a reorder keeps every card node",
    [...col.bgListEl.children].map((c) => kept.indexOf(c)), [2, 1, 0]);
  // [A, B, C] to [B, C, A] with the focus in A moves B and
  // C around A, never A; with no focus it moves A alone.
  const [A, B, C] = col.bgListEl.children;
  const moved = [];
  const realInsert = col.bgListEl.insertBefore.bind(col.bgListEl);
  col.bgListEl.insertBefore = (kid, ref) => (moved.push(kid), realInsert(kid, ref));
  const order = (els) => els.map((card) => rows.find((r) => card.textContent.includes(r.title)));
  const [ra, rb, rc] = order([A, B, C]);
  globalThis.document.activeElement = A.querySelector(".bg-card-stop");
  col.setSessions([rows[0], rb, rc, ra, ...rows.slice(4)], "a");
  check("ui-stream: a reorder never moves the card holding the focus",
    [[...col.bgListEl.children].map((c) => [A, B, C].indexOf(c)), moved.includes(A), moved.length], [[1, 2, 0], false, 2]);
  moved.length = 0;
  globalThis.document.activeElement = null;
  col.setSessions([rows[0], ra, rb, rc, ...rows.slice(4)], "a");
  check("ui-stream: with no focus the fewest cards move", [moved.length, [...col.bgListEl.children].map((c) => [A, B, C].indexOf(c))], [1, [0, 1, 2]]);
  moved.length = 0;
  globalThis.document.activeElement = B.querySelector(".bg-card-stop");
  col.setSessions([rows[0], rb, rc, ra, ...rows.slice(4)], "a");
  check("ui-stream: the focus in B, the next card along, keeps B in place too", [moved.includes(B), moved.length], [false, 1]);
  globalThis.document.activeElement = null;
  col.bgListEl.insertBefore = realInsert;
  const stop = col.bgListEl.children[0].querySelector(".bg-card-stop");
  // With no server the Stop fails on purpose; the card logs why, which is
  // kept here rather than printed.
  const logged = [];
  const realError = console.error;
  console.error = (...args) => logged.push(args.map(String).join(" "));
  try {
    await stop.click();
    await new Promise((r) => setTimeout(r, 50));
  } finally {
    console.error = realError;
  }
  const again = col.bgListEl.children[0].querySelector(".bg-card-stop");
  check("ui-stream: a failed Stop leaves a live button", [again.disabled, col.aborting.size], [false, 0]);
  check("ui-stream: a failed Stop logs why", logged.length === 1 && logged[0].startsWith("abort run1 failed Error: no connection"), true);
  col.setSessions(rows.map((r) => (r.state === "running" ? { ...r, state: "done", ended_at: r.started_at } : r)), "a");
  check("ui-stream: no running card, no ticker", timers.size, 0);
  restore();
  dom.restore();
}

// The sidebar keeps each session row's node by id.
// Ten firehose rows repaint in place; a new session moves the rows it
// pushes rather than building them again; an account or a title touches
// its own node only.
{
  const { streamDom, Node } = await import("./perf_fixtures.mjs");
  const dom = streamDom();
  globalThis.CSS ??= { escape: (s) => s };
  const { Sidebar } = await import("../ui/js/sidebar.js");
  const rows = Array.from({ length: 30 }, (_, i) => ({ id: `s${i}`, title: `Session ${i}`, cwd: `C:/p${i % 3}`, running: false }));
  const side = new Sidebar(dom.body.appendChild(new Node("aside")));
  side.setRows(rows);
  const nodes = () => new Map(side.el.querySelectorAll(".session-row").map((b) => [b.dataset.id, b]));
  const before = nodes();
  const made = dom.created;
  for (let i = 0; i < 10; i += 1) side.upsertRow({ ...rows[i], running: i % 2 === 0, title: `Renamed ${i}` });
  const same = (a, b) => [...a].every(([id, el]) => !b.has(id) || b.get(id) === el);
  check("ui-stream: firehose rows repaint the same row nodes", same(before, nodes()) && dom.created === made, true);
  side.upsertRow({ id: "s30", title: "New", cwd: "C:/p0", running: true });
  const after = nodes();
  check("ui-stream: a new session keeps every other row's node", same(before, after) && after.has("s30"), true);
  const footer = side.el.querySelector(".sidebar-footer-wrap");
  side.setAccount({ providers: [{ id: "claude_code", kind: "plan", plan: "max", logged_in: true }] });
  check("ui-stream: an account replaces the footer, no row",
    [side.el.querySelector(".sidebar-footer-wrap") !== footer, same(after, nodes())], [true, true]);
  side.setTitle("s29", "Retitled");
  check("ui-stream: a title repaints its own row",
    [nodes().get("s29") === after.get("s29"), nodes().get("s29").textContent.includes("Retitled"), same(after, nodes())], [true, true, true]);
  side.select("s28");
  check("ui-stream: a selection moves aria-current only",
    [nodes().get("s28").getAttribute("aria-current"), same(after, nodes())], ["true", true]);
  dom.restore();
}

// In the app a session off screen
// that starts running gets its stream back from where it stopped, loses
// it when it idles, and never before its `turn.done` came through (or a
// second passed); dev mode keeps the session on screen alone.
{
  const { StreamKeeper, GRACE_MS } = await import("../ui/js/streams.js");
  let now = 0;
  let timers = [];
  const clock = {
    setTimeout: (fn, ms) => (timers.push({ at: now + ms, fn }), timers.length),
    clearTimeout: (n) => (timers[n - 1].fn = null),
  };
  const tick = (ms) => {
    now += ms;
    for (const t of timers) if (t.fn && t.at <= now) (t.fn(), (t.fn = null));
  };
  const opened = [];
  const make = (keepBusy) => {
    const log = [];
    const keeper = new StreamKeeper({
      open: (id, after) => {
        const stream = { id, after, closed: false, abort() { this.closed = true; log.push(["close", id]); } };
        log.push(["open", id, after]);
        opened.push(stream);
        return stream;
      },
      keepBusy,
      timers: clock,
    });
    return { keeper, log };
  };
  const { keeper, log } = make(true);
  keeper.show("a", 7);
  keeper.row({ id: "a", running: false });
  keeper.show("b", 3);
  check("streams: a session left idle closes once its grace passes", log.slice(), [["open", "a", 7], ["open", "b", 3]]);
  tick(GRACE_MS);
  check("streams: then its stream closes", log.at(-1), ["close", "a"]);
  keeper.row({ id: "a", running: true });
  check("streams: a background session that starts running follows again from its last seq", log.at(-1), ["open", "a", 7]);
  keeper.row({ id: "a", running: false });
  check("streams: its idle row alone does not close it before turn.done", keeper.has("a"), true);
  keeper.turnDone("a");
  check("streams: its turn.done does", [keeper.has("a"), log.at(-1)], [false, ["close", "a"]]);
  keeper.row({ id: "c", running: true });
  check("streams: a session never followed gets no stream", keeper.has("c"), false);
  keeper.row({ id: "b", running: false });
  check("streams: the session on screen keeps its stream", keeper.has("b"), true);

  const dev = make(false);
  dev.keeper.show("a", 7);
  dev.keeper.row({ id: "a", running: true });
  dev.keeper.show("b", 3);
  check("streams: dev mode keeps only the session on screen", [dev.keeper.has("a"), dev.keeper.has("b")], [false, true]);
  dev.keeper.row({ id: "a", running: true });
  check("streams: and follows no background session", dev.keeper.has("a"), false);

  // A session with an empty log, left after its header
  // frame (no seq) came through, resumes from 0, never past its first item.
  const empty = make(true);
  empty.keeper.show("e", 0);
  empty.keeper.note("e", null);
  empty.keeper.row({ id: "e", running: false });
  empty.keeper.show("b", 3);
  tick(GRACE_MS);
  empty.keeper.row({ id: "e", running: true });
  check("streams: an empty log left after its header resumes from 0", empty.log.at(-1), ["open", "e", 0]);
  empty.keeper.note("e", 4);
  empty.keeper.note("e", 2);
  empty.keeper.note("e", null);
  check("streams: only a higher numbered item moves the resume point", empty.keeper.seqs.get("e"), 4);

  // A stream whose start failed is forgotten, so the
  // next show opens it again.
  const failing = make(true);
  failing.keeper.show("f", 2);
  failing.keeper.failed("f", opened.at(-1));
  failing.keeper.show("f", 2);
  check("streams: a failed start is opened again on the next show", failing.log.filter((l) => l[0] === "open"), [["open", "f", 2], ["open", "f", 2]]);
}

// The mascot overlay tints a state's strip once,
// draws only when the frame index moves (8 a second, not every display
// frame), and draws nothing while its window is hidden.
{
  const saved = {};
  for (const k of ["document", "window", "location", "performance", "setTimeout", "clearTimeout", "requestAnimationFrame", "cancelAnimationFrame", "Image", "getComputedStyle", "matchMedia"]) {
    saved[k] = Object.getOwnPropertyDescriptor(globalThis, k);
  }
  const set = (k, v) => Object.defineProperty(globalThis, k, { value: v, configurable: true, writable: true });
  let now = 0;
  let timers = [];
  const counts = { readbacks: 0, draws: 0 };
  const context = (onScreen) => ({
    clearRect() {},
    drawImage() {
      if (onScreen) counts.draws += 1;
    },
    getImageData: (x, y, w, h) => (counts.readbacks += 1, { data: new Uint8ClampedArray(w * h * 4) }),
    putImageData() {},
  });
  const visible = { getContext: () => context(true), hidden: false };
  const listeners = {};
  set("performance", { now: () => now });
  set("setTimeout", (fn, ms = 0) => (timers.push({ at: now + ms, fn }), timers.length));
  set("clearTimeout", () => {});
  set("requestAnimationFrame", (fn) => (timers.push({ at: now + 16, fn: () => fn(now) }), timers.length));
  set("cancelAnimationFrame", () => {});
  set("getComputedStyle", () => ({ getPropertyValue: () => "" }));
  set("Image", class {
    set src(_) {
      queueMicrotask(() => this.onload());
    }
  });
  set("document", {
    hidden: false,
    getElementById: (id) => (id === "sprite" ? visible : { hidden: false, textContent: "" }),
    createElement: () => ({ getContext: () => context(false) }),
    addEventListener: (type, fn) => (listeners[type] = fn),
    documentElement: {},
  });
  const order = [];
  set("window", {
    __TAURI__: {
      core: { invoke: (name) => (order.push(name), name === "mascot_state" ? Promise.resolve({ state: "thinking", bubble: null }) : new Promise(() => {})) },
      event: { listen: async (name) => order.push(`listen ${name}`) },
    },
  });
  const advance = async (ms) => {
    const end = now + ms;
    for (;;) {
      await new Promise((r) => saved.setTimeout.value(r, 0));
      timers.sort((a, b) => a.at - b.at);
      const next = timers[0];
      if (!next || next.at > end) break;
      timers = timers.slice(1);
      now = next.at;
      next.fn();
    }
    now = end;
  };
  await import("../ui/js/overlay.js?ui-stream");
  await advance(1);
  check("overlay: it asks the state already true once it listens",
    order.filter((n) => n !== "pet_skin"), ["listen omnix://mascot", "mascot_state"]);
  counts.draws = 0;
  await advance(2000);
  check("overlay: one strip tinted per state shown, idle then thinking", counts.readbacks, 2);
  check("overlay: drawn once per frame index, eight a second", counts.draws >= 15 && counts.draws <= 17, true);
  globalThis.document.hidden = true;
  listeners.visibilitychange?.();
  const drawn = counts.draws;
  await advance(2000);
  check("overlay: a hidden panel draws nothing", counts.draws, drawn);
  for (const [k, d] of Object.entries(saved)) {
    if (d) Object.defineProperty(globalThis, k, d);
    else delete globalThis[k];
  }
}

// A launch whose command exits at once
// rejects with the sentence and the log it already wrote; the Servers row
// then shows the sentence and keeps Open log.
{
  const { streamDom } = await import("./perf_fixtures.mjs");
  const dom = streamDom();
  const { RightColumn } = await import("../ui/js/rightcol.js");
  const col = Object.create(RightColumn.prototype);
  const make = (tag) => globalThis.document.createElement(tag);
  Object.assign(col, {
    serverRowsEl: make("div"),
    serverEmptyEl: make("div"),
    serverStatus: new Map(),
    serverLogs: new Map(),
    serverErrors: new Map(),
    serverEntries: [{ name: "web", port: 5173 }],
    serversExpanded: false,
    currentCwd: "C:/p",
  });
  const log = "C:/fake-home/logs/launch-web-d9bc91.log";
  const sentence = "web exited (exit code: 3) before port 5173 answered";
  const savedFetch = globalThis.fetch;
  const savedError = console.error;
  globalThis.fetch = async () => ({
    ok: false,
    status: 500,
    text: async () => JSON.stringify({ error: sentence, log }),
  });
  console.error = () => {};
  col.renderServerRows();
  const [row] = col.serverRowsEl.children;
  await col.startServer(col.serverEntries[0], row.children[0], row.querySelector(".server-play"));
  globalThis.fetch = savedFetch;
  console.error = savedError;
  const failed = col.serverRowsEl.children[0];
  check("no-console: a failed start marks the row", col.serverStatus.get("web"), "error");
  check("no-console: the row says why", failed.querySelector(".server-error")?.textContent, sentence);
  check("no-console: and keeps Open log for the log it wrote",
    [failed.querySelector(".server-log")?.textContent, failed.querySelector(".server-log")?.title], ["Open log", log]);
  dom.restore?.();
}

// A folder dialog that failed (not cancelled) rejects
// `pickFolder` with the command's own message, and each of app.js's folder
// callers catches it into the composer's refusal line rather than leaving an
// unhandled rejection.
{
  const savedTauri = globalThis.window.__TAURI__;
  globalThis.window.__TAURI__ = {
    event: { listen: async () => () => {} },
    core: {
      invoke: async (command) => {
        if (command === "pick_folder") throw "folder dialog: Access is denied. (0x80070005)";
        return null;
      },
    },
  };
  const dialogApi = await import("../ui/js/api.js?dialog");
  let said = null;
  try {
    await dialogApi.pickFolder();
  } catch (err) {
    said = String(err);
  }
  check("native-dialogs: a failed folder dialog rejects with its message", said, "folder dialog: Access is denied. (0x80070005)");
  globalThis.window.__TAURI__ = savedTauri;
  const { readFileSync } = await import("node:fs");
  const app = readFileSync(new URL("../ui/js/app.js", import.meta.url), "utf8");
  const calls = app.match(/await api\.pickFolder\(\)/g) ?? [];
  const caught = app.match(/try \{\s*cwd = await api\.pickFolder\(\);\s*\} catch \(err\) \{\s*composer\.showRefusal\("", String\(err\)\);\s*return;/g) ?? [];
  check("native-dialogs: every folder pick in app.js says a failure in the composer", [calls.length, caught.length], [2, 2]);
}

// The desktop `!` shell mode. A fake pty that answers a marker script
// as a POSIX shell would: it echoes what it was sent (markers split, so the
// echo never holds one whole), then prints the begin marker, the command's
// output and the end marker with the code. `echo X` prints X; `exit N`
// prints nothing and ends with N.
function fakeShellPty(writes = []) {
  let listener = null;
  return {
    shell: "/bin/bash",
    listen(fn) {
      listener = fn;
    },
    async write(text) {
      writes.push(text);
      const m = /'OMNIX-BEG''IN-([0-9a-f]+)'; \{\r([\s\S]*?)\r\};/.exec(text);
      if (!m) return;
      const [, nonce, command] = m;
      const exit = /^exit (\d+)$/.exec(command.trim());
      const out = exit ? "" : command.replace(/^echo /, "") + "\r\n";
      setTimeout(() => {
        listener?.(`${text.replace(/\r/g, "\r\n")}\x1b[32m`);
        listener?.(`OMNIX-BEGIN-${nonce}\r\n${out}\x1b[0mOMNIX-END-${nonce}:${exit ? exit[1] : 0}\r\n$ `);
      }, 0);
    },
    close() {},
  };
}

async function settle(until, rounds = 200) {
  for (let i = 0; i < rounds && !until(); i++) await new Promise((r) => setTimeout(r, 0));
}

// `!echo hi` and Enter runs through the shell route, never a turn,
// with the body `tui_routes::shell` takes; the hint shows while the draft
// starts with `!`.
try {
  const savedLocation = Object.getOwnPropertyDescriptor(globalThis, "location");
  const savedFetch = globalThis.fetch;
  const savedTauri = globalThis.window.__TAURI__;
  delete globalThis.window.__TAURI__;
  Object.defineProperty(globalThis, "location", {
    value: { search: "?port=4999&token=t", origin: "http://127.0.0.1:4999" },
    configurable: true,
    writable: true,
  });
  const requests = [];
  globalThis.fetch = async (url, init = {}) => {
    requests.push([init.method ?? "GET", String(url).replace("http://127.0.0.1:4999", ""), init.body ? JSON.parse(init.body) : null]);
    return { ok: true, status: 204, text: async () => "" };
  };
  const shellApi = await import("../ui/js/api.js?shell");
  if (savedLocation) Object.defineProperty(globalThis, "location", savedLocation);
  const { ShellLines } = await import("../ui/js/shell.js");
  const { streamDom } = await import("./perf_fixtures.mjs");
  const dom = streamDom();
  const { Composer } = await import("../ui/js/composer.js");
  const writes = [];
  const lines = new ShellLines({ api: shellApi, openPty: async () => fakeShellPty(writes) });
  const c = new Composer(document.createElement("div"), {
    onSend: (text) => shellApi.sendTurn("s1", text),
    onShell: (command) => lines.run("s1", command),
  });
  c.input.value = "!echo hi";
  await c.input.dispatch("input");
  check("a draft starting with ! shows the shell mode hint",
    [c.shellHintEl?.hidden, /shell/i.test(c.shellHintEl?.textContent ?? "")], [false, true]);
  await c.input.dispatch("keydown", { key: "Enter", shiftKey: false });
  await settle(() => requests.some(([m]) => m === "POST"));
  const posts = requests.filter(([m]) => m === "POST");
  check("!echo hi posts the shell route once and no turn", posts,
    [["POST", "/sessions/s1/shell", { command: "echo hi", output: "hi\n", exit_code: 0, interrupted: false }]]);
  check("the field is cleared and the hint hidden after the run", [c.input.value, c.shellHintEl?.hidden], ["", true]);
  check("the command ran in the session's pty between two markers",
    writes.some((w) => w.includes("echo hi") && w.includes("'OMNIX-BEG''IN-")), true);
  const appSource = (await import("node:fs")).readFileSync(new URL("../ui/js/app.js", import.meta.url), "utf8");
  check("app.js hands a ! line to the shell runner for the active session",
    /onShell: \(command\) => shellLines\.run\(activeSessionId, command\)/.test(appSource), true);
  dom.restore();
  globalThis.fetch = savedFetch;
  globalThis.window.__TAURI__ = savedTauri;
} catch (e) {
  check("the composer's ! line runs", String(e), "no error");
}

// A replayed `shell` item draws exactly one card with the command,
// its output and exit 0, read from the fields the terminal's parity test
// logs (`command`, `output`, `exit_code`, `interrupted`); a running card
// drawn while the line ran is replaced by it, never kept beside it.
try {
  const { shellFields } = await import("../ui/js/items.js");
  check("the shell item's fields",
    shellFields({ command: "cargo --version", output: "cargo 1.90.0\n", exit_code: 0 }),
    { command: "cargo --version", output: "cargo 1.90.0\n", exitCode: 0, interrupted: false, state: "done", status: "exit 0" });
  const { streamDom } = await import("./perf_fixtures.mjs");
  const dom = streamDom();
  const { Transcript } = await import("../ui/js/transcript.js");
  const t = dom.transcript(Transcript);
  t.showShellRunning("echo hi");
  const running = t.container.querySelectorAll(".shell-card");
  check("a running line draws one card in its running state",
    [running.length, running[0]?.classList.contains("is-running"), /Running/.test(running[0]?.textContent ?? "")], [1, true, true]);
  t.apply("shell", { command: "echo hi", output: "hi\n", exit_code: 0 });
  const cards = t.container.querySelectorAll(".shell-card");
  check("one card once the item lands", cards.length, 1);
  const card = cards[0];
  check("the card shows the command, the output and exit 0", [
    card?.dataset.command,
    card?.querySelector(".shell-command")?.textContent,
    /\bhi\b/.test(card?.querySelector(".exec-output")?.textContent ?? ""),
    card?.querySelector(".tool-card-exit")?.textContent,
    card?.classList.contains("is-running"),
    card?.classList.contains("is-failed"),
  ], ["echo hi", "! echo hi", true, "exit 0", false, false]);
  dom.restore();
} catch (e) {
  check("a shell item draws its card", String(e), "no error");
}

// A nonzero exit reads failed, as the terminal's `Failed (exit
// 101)`; an interrupted line reads Interrupted, never failed.
try {
  const { shellFields } = await import("../ui/js/items.js");
  check("a nonzero exit is failed",
    shellFields({ command: "cargo test", output: "", exit_code: 101 }),
    { command: "cargo test", output: "", exitCode: 101, interrupted: false, state: "failed", status: "Failed (exit 101)" });
  check("an interrupted line",
    [shellFields({ command: "sleep 9", output: "", exit_code: null, interrupted: true }).state,
      shellFields({ command: "sleep 9", output: "", exit_code: null, interrupted: true }).status],
    ["interrupted", "Interrupted"]);
  const { streamDom } = await import("./perf_fixtures.mjs");
  const dom = streamDom();
  const { Transcript } = await import("../ui/js/transcript.js");
  const t = dom.transcript(Transcript);
  t.apply("shell", { command: "cargo test", output: "test a ... FAILED\n", exit_code: 101 });
  const card = t.container.querySelectorAll(".shell-card")[0];
  check("the failed card says so in red", [
    card?.classList.contains("is-failed"),
    card?.querySelector(".tool-card-failed")?.textContent,
  ], [true, "Failed (exit 101)"]);
  dom.restore();
  // The runner ports `tui/shell.rs`: a nonzero end marker posts its code.
  const posted = [];
  const { ShellLines } = await import("../ui/js/shell.js");
  const lines = new ShellLines({
    api: { shell: async (id, card) => posted.push([id, card]) },
    openPty: async () => fakeShellPty(),
  });
  await lines.run("s2", "exit 3");
  check("a failed line posts its exit code", posted, [["s2", { command: "exit 3", output: "", exit_code: 3, interrupted: false }]]);
  // A line that never ends is stopped (Esc): its terminal closes, what it
  // printed is kept, and the card says interrupted with no code.
  posted.length = 0;
  let closed = 0;
  const hanging = {
    shell: "/bin/bash",
    listener: null,
    listen(fn) {
      this.listener = fn;
    },
    async write(text) {
      const m = /'OMNIX-BEG''IN-([0-9a-f]+)'/.exec(text);
      if (m) setTimeout(() => this.listener?.(`OMNIX-BEGIN-${m[1]}\r\nwaiting\r\n`), 0);
    },
    close() {
      closed += 1;
    },
  };
  const stopper = new ShellLines({ api: { shell: async (id, card) => posted.push([id, card]) }, openPty: async () => hanging });
  const runningLine = stopper.run("s3", "sleep 99");
  await settle(() => hanging.listener && stopper.cancel);
  await new Promise((r) => setTimeout(r, 5));
  check("Esc stops a running line", stopper.stop(), true);
  await runningLine;
  check("a stopped line posts interrupted with what it printed", [posted, closed],
    [[["s3", { command: "sleep 99", output: "waiting\n", exit_code: null, interrupted: true }]], 1]);
} catch (e) {
  check("a failed shell line", String(e), "no error");
}

// A cut card's output fits the server's 16 KiB cap with one
// banner whose counts match the input, as `truncate_middle` cuts it, so
// `cap_output` never cuts it a second time through the client's banner.
try {
  const { fitCard, capMiddle } = await import("../ui/js/shell.js");
  const big = Array.from({ length: 6000 }, (_, i) => `${i + 1}`).join("\n") + "\n";
  const bigBytes = new TextEncoder().encode(big).length;
  const [, out] = fitCard("seq 6000", big);
  const banners = out.match(/Warning: truncated output \(original size: (\d+) bytes, (\d+) lines dropped\)/g) ?? [];
  const [, stated, dropped] = /original size: (\d+) bytes, (\d+) lines/.exec(banners[0] ?? "") ?? [];
  const kept = out.split("\n").filter((l) => /^\d+$/.test(l)).length;
  check("a cut card fits the server cap with one true banner", [
    new TextEncoder().encode(out).length <= 16384,
    banners.length,
    Number(stated),
    kept + Number(dropped),
  ], [true, 1, bigBytes, 6000]);
  check("a cut card keeps whole lines", out.split("\n").every((l) => /^\d+$/.test(l) || l.startsWith("Warning:")), true);
  const wide = "é".repeat(20000);
  const cut = capMiddle(wide, 16384);
  check("one long line is cut on a char boundary under the cap",
    [new TextEncoder().encode(cut).length <= 16384, cut.includes("�"), /0 lines dropped/.test(cut)], [true, false, true]);
} catch (e) {
  check("the card cap", String(e), "no error");
}

// A card post that fails after the command ran never puts
// the line back for a second run, and the terminal closes as the TUI's does.
try {
  const { streamDom } = await import("./perf_fixtures.mjs");
  const dom = streamDom();
  const { ShellLines } = await import("../ui/js/shell.js");
  const { Composer } = await import("../ui/js/composer.js");
  let closed = 0;
  const pty = fakeShellPty();
  pty.close = () => (closed += 1);
  const lines = new ShellLines({ api: { shell: async () => Promise.reject(new Error("offline")) }, openPty: async () => pty });
  const c = new Composer(document.createElement("div"), { onShell: (command) => lines.run("s4", command) });
  c.input.value = "!echo once";
  await c.input.dispatch("keydown", { key: "Enter", shiftKey: false });
  await settle(() => closed > 0);
  check("a failed card post keeps the field empty and closes the terminal", [c.input.value, closed, lines.ptys.has("s4")], ["", 1, false]);
  const refused = new ShellLines({ api: {}, openPty: async () => Promise.reject(new Error("no terminal")) });
  const c2 = new Composer(document.createElement("div"), { onShell: (command) => refused.run("s5", command) });
  c2.input.value = "!echo again";
  await c2.input.dispatch("keydown", { key: "Enter", shiftKey: false });
  await settle(() => c2.input.value !== "");
  check("a line that never ran comes back", c2.input.value, "!echo again");
  const { Transcript } = await import("../ui/js/transcript.js");
  const t = dom.transcript(Transcript);
  t.showShellRunning("sleep 5");
  t.apply("shell", { command: "ls", output: "a\n", exit_code: 0 });
  check("another client's card leaves this client's line running",
    t.container.querySelectorAll(".shell-card.is-running").length, 1);
  t.apply("shell", { command: "sleep 5", output: "", exit_code: 0 });
  check("its own card replaces the running one",
    [t.container.querySelectorAll(".shell-card.is-running").length, t.container.querySelectorAll(".shell-card").length], [0, 2]);
  dom.restore();
} catch (e) {
  check("a failed card post", String(e), "no error");
}

// The marker script and the reader, as `tui/shell.rs` tests them.
try {
  const { familyOf, script, strip, readMarkers } = await import("../ui/js/shell.js");
  check("shell families", ["pwsh.exe", "C:\\Windows\\system32\\cmd.exe", "/bin/bash"].map(familyOf), ["powershell", "cmd", "posix"]);
  for (const family of ["posix", "powershell", "cmd"]) {
    const text = script(family, "ls # list\nls -a", "7");
    check(`a ${family} script never echoes its markers whole`,
      [text.includes("OMNIX-BEGIN-7"), text.includes("OMNIX-END-7"), text.includes("ls # list\rls -a\r"), text.endsWith("\r")],
      [false, false, true, true]);
  }
  check("strip drops escapes and keeps a redrawn line's last draw",
    strip("\u001b[32mgreen\u001b[0m\r\n\u001b]0;title\u000750%\r100%\r\na\u001b[3Cb\u001b[5;1Hnext"), "green\n100%\na   b\nnext");
  check("the reader takes the lines between the markers and the code",
    readMarkers("$ junk\nOMNIX-BEGIN-9\nhi\n\nOMNIX-END-9:2\n$ ", "9"), { begun: true, output: "hi\n", ended: 2 });
} catch (e) {
  check("the marker helpers", String(e), "no error");
}

// A replayed `hook` item draws one muted row (event, program,
// outcome, message) in the terminal's words, and a `system: true` user
// item a System line, never a user bubble, still counted among the user
// items a fork's ordinal counts.
try {
  const { hookRowText } = await import("../ui/js/items.js");
  check("a hook row's words", [
    hookRowText({ event: "Stop", type: "command", command: "lint.sh", async: true, outcome: "blocked", message: "tests fail\nmore" }),
    hookRowText({ event: "PreToolUse", type: "agent", agent: "s9", outcome: "ok" }),
    hookRowText({ event: "PostToolUse", type: "command", command: "fmt", outcome: "error", message: "hook exited with code 3" }),
  ], ["Stop hook lint.sh blocked: tests fail", "PreToolUse hook agent ran", "PostToolUse hook fmt failed: hook exited with code 3"]);
  const { streamDom } = await import("./perf_fixtures.mjs");
  const dom = streamDom();
  const { Transcript } = await import("../ui/js/transcript.js");
  const t = dom.transcript(Transcript);
  t.resetSession("s1");
  t.apply("user", { text: "run the tests" });
  t.apply("hook", { event: "Stop", type: "command", command: "lint.sh", async: true, outcome: "blocked", message: "tests fail" });
  t.apply("user", { text: "tests fail", system: true });
  const hooks = t.container.querySelectorAll(".is-hook");
  check("one muted hook row", [hooks.length, hooks[0]?.classList.contains("notice"), hooks[0]?.textContent],
    [1, true, "Stop hook lint.sh blocked: tests fail"]);
  const system = t.container.querySelectorAll(".is-system");
  check("a system turn is a System line, not a user bubble", [
    t.container.querySelectorAll(".user-turn").length,
    system.length,
    system[0]?.querySelector(".turn-label")?.textContent,
    system[0]?.querySelector(".system-turn-text")?.textContent,
    system[0]?.querySelector(".user-fork") ?? null,
    t.userTurnCount,
  ], [1, 1, "System", "tests fail", null, 2]);
  dom.restore();
} catch (e) {
  check("the hook row and the System line", String(e), "no error");
}

// The composer's ultrathink keyword, `/permissions`, `/model <id>
// [effort]` and the picker's presets row, each as the fields the next
// `POST /sessions/{id}/turns` carries.
try {
  globalThis.location ??= { search: "" };
  globalThis.window ??= {};
  const c = await import("../ui/js/composer.js");
  const five = ["low", "medium", "high", "xhigh", "max"];
  // The terminal's own cases (`tui/ultrathink.rs` reads the same file),
  // so the two detectors cannot drift apart.
  const { readFileSync } = await import("node:fs");
  const cases = JSON.parse(readFileSync(new URL("../../omnix/src/tui/ultrathink_cases.json", import.meta.url), "utf8"));
  check("the shared ultrathink cases fire as the fixture says",
    cases.filter((k) => c.mentionsUltrathink(k.text) !== k.fires).map((k) => k.text), []);
  check("ultrathink as a word picks xhigh", c.ultrathinkEffort("think about ultrathink", five), "xhigh");
  check("ultrathink with no efforts sends none", c.ultrathinkEffort("ultrathink", []), null);
  check("ultrathink falls back below xhigh, never to max", c.ultrathinkEffort("ULTRATHINK.", ["low", "high", "max"]), "high");
  check("ultrathink never picks max or ultra", c.ultrathinkEffort("ultrathink", ["low", "medium", "high", "max", "ultra"]), "high");
  check("ultrathink with low alone sends low", c.ultrathinkEffort("ultrathink", ["low"]), "low");
  check("the status line says a one turn /effort wins",
    c.ultrathinkLine("ultrathink", { once: "low", efforts: five, sent: "low", model: "claude-opus-5-5" }),
    "ultrathink: /effort low wins for this turn");
  check("the status line names the raised level",
    c.ultrathinkLine("ultrathink", { once: null, efforts: five, raised: "xhigh", sent: "xhigh", model: "claude-opus-5-5" }),
    "ultrathink: effort xhigh for this turn");
  check("the status line says the effort stays",
    c.ultrathinkLine("ultrathink", { once: null, efforts: five, raised: null, sent: "max", model: "claude-opus-5-5" }),
    "ultrathink: effort stays max, at or above xhigh");
  check("the status line says the model takes no effort",
    c.ultrathinkLine("ultrathink", { once: null, efforts: [], raised: null, sent: null, model: "claude-haiku-4-5" }),
    "ultrathink: claude-haiku-4-5 takes no effort setting");
  check("the status line says no routes are loaded",
    c.ultrathinkLine("ultrathink", { once: null, efforts: [], loaded: false }),
    "ultrathink: no routes are loaded yet, so no effort is sent");
  check("a session command with none open says so",
    ["model", "preset", "permissions"].map((name) => c.noSessionLine(name)),
    ["Open a session first: /model sets its model",
      "Open a session first: /preset sets its model and effort",
      "Open a session first: /permissions sets its next turn's mode"]);
  check("no keyword, no status line", c.ultrathinkLine("plain", { once: "low", efforts: five }), null);
  check("ultrathink falls back to high", c.ultrathinkEffort("ultrathink", ["low", "medium", "high"]), "high");

  const choice = { provider: "claude_code", model: "claude-opus-5-5", effort: "medium" };
  check("the body takes the keyword's effort over the picker's",
    c.turnFields("ultrathink it", { choice, once: null, mode: "plan", efforts: five }),
    { model: "claude-opus-5-5", provider: "claude_code", effort: "xhigh", mode: "plan", ultrathink: "xhigh" });
  check("a one turn /effort wins over the keyword",
    c.turnFields("ultrathink it", { choice, once: "low", mode: null, efforts: five }),
    { model: "claude-opus-5-5", provider: "claude_code", effort: "low", mode: null, ultrathink: null });
  check("ultrathink never lowers the picker's effort",
    c.turnFields("ultrathink it", { choice: { ...choice, effort: "max" }, once: null, mode: null, efforts: five }),
    { model: "claude-opus-5-5", provider: "claude_code", effort: "max", mode: null, ultrathink: null });
  check("ultrathink never lowers a candidate's configured effort",
    c.turnFields("ultrathink", { choice: null, once: null, mode: null, efforts: five, configured: "max" }),
    { model: null, provider: null, effort: null, mode: null, ultrathink: null });
  check("ultrathink keeps a Codex ultra",
    c.turnFields("ultrathink", { choice: { ...choice, effort: "ultra" }, once: null, mode: null, efforts: [...five, "ultra"] }).effort, "ultra");
  check("no keyword and no pick sends no effort",
    c.turnFields("plain", { choice: null, once: null, mode: null, efforts: five }),
    { model: null, provider: null, effort: null, mode: null, ultrathink: null });

  // The word typed into a running turn raises the
  // rest of it, never lowering it, with the terminal's words.
  check("steer: ultrathink raises a turn running at low to xhigh",
    c.steerEffort("ultrathink harder", { efforts: five, current: "low" }), "xhigh");
  check("steer: ultrathink raises a turn with no known effort",
    c.steerEffort("ultrathink", { efforts: five, current: null }), "xhigh");
  check("steer: ultrathink never lowers a turn running at max",
    c.steerEffort("ultrathink", { efforts: five, current: "max" }), null);
  check("steer: ultrathink at the same level raises nothing",
    c.steerEffort("ultrathink", { efforts: five, current: "xhigh" }), null);
  check("steer: no keyword, no effort", c.steerEffort("plain", { efforts: five, current: "low" }), null);
  check("steer: a model with no efforts sends none", c.steerEffort("ultrathink", { efforts: [], current: null }), null);
  check("steer: the raised line",
    c.ultrathinkSteerLine("ultrathink harder", { efforts: five, raised: "xhigh", current: "low", model: "claude-opus-5-5" }),
    "ultrathink: asked for xhigh");
  check("steer: the line when the loop's raised route item arrives",
    c.ultrathinkRaisedLine("xhigh"), "ultrathink: the rest of this turn runs at xhigh");
  check("steer: a turn with no route item yet says its effort is not known",
    c.ultrathinkSteerLine("ultrathink", { efforts: [], known: false }),
    "ultrathink: this turn's effort is not known yet, so no effort is sent");
  {
    const turns = new c.RunningTurns();
    check("steer: a turn with no route item yet is unknown", turns.get("s1"), null);
    turns.route("s1", { provider: "anthropic", model: "m", effort: "max", planned: true });
    check("steer: the planned route is what it runs at", turns.get("s1"), { effort: "max", provider: "anthropic", model: "m" });
    turns.done("s1");
    check("steer: turn.done forgets it, so turn 2 never compares against turn 1", turns.get("s1"), null);
  }
  {
    // A raise is no pick: the planned route, the raised one and the final
    // one of a raised turn leave the session's own effort in the picker.
    const planned = { provider: "deepseek", model: "A", planned: true, effort: "low" };
    const raised = { provider: "deepseek", model: "A", raised: true, effort: "xhigh" };
    const final = { provider: "anthropic", model: "B", effort: "xhigh" };
    const trio = (provider, model, effort) => ({ provider, model, effort });
    check("steer: the planned route is the pick", c.routePick(planned, { planned }), trio("deepseek", "A", "low"));
    check("steer: a raised route leaves the picker alone", c.routePick(raised, { planned }), undefined);
    check("steer: the final route of a raised turn reads as the planned one, trio together, after a failover too",
      c.routePick(final, { planned, raisedTurn: true }), trio("deepseek", "A", "low"));
    check("steer: the final route of an unraised turn is its own trio",
      c.routePick({ provider: "anthropic", model: "B", effort: "high" }, { planned }), trio("anthropic", "B", "high"));
    check("steer: the chip shows a raised item's level while the picker is left alone",
      [c.routeChip(raised, c.routePick(raised, { planned })), c.routePick(raised, { planned })],
      [trio("deepseek", "A", "xhigh"), undefined]);
    check("steer: the chip shows the pick for any other route", c.routeChip(planned, c.routePick(planned, { planned })), trio("deepseek", "A", "low"));
    check("steer: a raised turn with no planned item known picks nothing rather than a mix",
      c.routePick(final, { planned: null, raisedTurn: true }), undefined);
  }
  check("steer: a CLI route keeps its effort and the next turn takes the level",
    ["claude_code", "codex"].map((provider) =>
      c.ultrathinkSteerLine("ultrathink", { efforts: five, raised: "xhigh", current: "low", model: "m", provider })),
    ["ultrathink: claude_code keeps its effort for this turn; the next turn runs at xhigh",
      "ultrathink: codex keeps its effort for this turn; the next turn runs at xhigh"]);
  check("steer: an API route's raise reads as before",
    c.ultrathinkSteerLine("ultrathink", { efforts: five, raised: "xhigh", current: "low", model: "m", provider: "anthropic" }),
    "ultrathink: asked for xhigh");
  check("steer: a CLI route that stays says it stays",
    c.ultrathinkSteerLine("ultrathink", { efforts: five, raised: null, current: "max", model: "m", provider: "claude_code" }),
    "ultrathink: effort stays max, at or above xhigh");
  check("steer: the line when the turn stays",
    c.ultrathinkSteerLine("ultrathink", { efforts: five, raised: null, current: "max", model: "claude-opus-5-5" }),
    "ultrathink: effort stays max, at or above xhigh");
  check("steer: the line for a model taking none",
    c.ultrathinkSteerLine("ultrathink", { efforts: [], raised: null, current: null, model: "claude-haiku-4-5" }),
    "ultrathink: claude-haiku-4-5 takes no effort setting");
  check("steer: the line before the routes load",
    c.ultrathinkSteerLine("ultrathink", { efforts: [], loaded: false }),
    "ultrathink: no routes are loaded yet, so no effort is sent");
  check("steer: no keyword, no line", c.ultrathinkSteerLine("plain", { efforts: five, current: "low" }), null);
  {
    // The sender hands `effort` to the app's steer command, as the browser
    // dev path posts it.
    const calls = [];
    const savedTauri = globalThis.window.__TAURI__;
    globalThis.window.__TAURI__ = { event: { listen: async () => () => {} }, core: { invoke: async (command, args) => (calls.push([command, args]), null) } };
    const steerApi = await import("../ui/js/api.js?steer");
    await steerApi.steer("s1", "ultrathink harder", "t1", "xhigh");
    await steerApi.steer("s1", "also the docs", "t1");
    globalThis.window.__TAURI__ = savedTauri;
    check("steer: the command gets the effort a raise carries",
      calls.filter(([command]) => command === "steer"),
      [["steer", { id: "s1", text: "ultrathink harder", expectedTurn: "t1", effort: "xhigh" }],
        ["steer", { id: "s1", text: "also the docs", expectedTurn: "t1", effort: undefined }]]);
  }

  check("/permissions takes the server's words, ask read as default",
    ["default", "plan", "acceptEdits", "dontAsk", "bypassPermissions", "auto", "ask", "nope"].map((w) => c.permissionsMode(w)),
    ["default", "plan", "acceptEdits", "dontAsk", "bypassPermissions", "auto", "default", null]);

  const candidates = [{ provider: "claude_code", model: "claude-opus-5-5", efforts: five }];
  const models = [
    { provider: "claude_code", model: "claude-opus-5-5", alias: "opus", efforts: five },
    { provider: "anthropic", model: "claude-sonnet-5-5", alias: "sonnet", efforts: ["low", "medium", "high"] },
    { provider: "claude_code", model: "claude-haiku-4-5", alias: "haiku", efforts: [] },
  ];
  check("/model <id> <effort>", c.modelArgs("sonnet high", candidates, models),
    { provider: "anthropic", model: "claude-sonnet-5-5", effort: "high" });
  check("/model <id> alone", c.modelArgs("Opus", candidates, models),
    { provider: "claude_code", model: "claude-opus-5-5", effort: null });
  check("/model with an effort the model lacks", c.modelArgs("sonnet max", candidates, models),
    { error: "Unknown effort max; claude-sonnet-5-5 takes: low, medium, high" });
  check("/model with an effort on a model taking none", c.modelArgs("haiku high", candidates, models),
    { error: "claude-haiku-4-5 takes no effort setting" });
  check("/model refuses a third argument", c.modelArgs("sonnet high extra", candidates, models),
    { error: "/model <name> [effort]: one model and at most one effort" });
  check("/model with an unknown id lists the choices", c.modelArgs("gpt-9", candidates, models),
    { error: "Unknown model gpt-9; this session can pick: claude-opus-5-5 (opus), claude-sonnet-5-5 (sonnet), claude-haiku-4-5 (haiku)" });

  const presets = [
    { name: "deep", model: "claude-opus-5-5", effort: "max", capability: null },
    { name: "fast", model: "claude-sonnet-5-5", effort: "low", capability: "default" },
    { name: "review", model: "claude-opus-5-5", effort: null, capability: "review" },
    { name: "gone", model: "gpt-9", effort: null, capability: null },
  ];
  const sections = c.pickerSections(candidates, models);
  const rows = c.presetRows(presets, sections, "default");
  check("presets of this capability whose model the route offers", rows, [
    { name: "deep", provider: "claude_code", model: "claude-opus-5-5", effort: "max" },
    { name: "fast", provider: "anthropic", model: "claude-sonnet-5-5", effort: "low" },
  ]);

  const { streamDom } = await import("./perf_fixtures.mjs");
  const dom = streamDom();
  let picked = null;
  const picker = c.buildModelPicker(candidates, null, (...pick) => { picked = pick; }, null, models, rows);
  check("the picker heads its list with Presets",
    picker.querySelectorAll(".model-picker-group").map((h) => h.textContent)[0], "Presets");
  const presetEls = picker.querySelectorAll(".model-picker-preset");
  check("one row per preset, named with its model and effort",
    presetEls.map((r) => r.textContent), ["deepOpus 5.5 · Max", "fastSonnet 5.5 · Low"]);
  presetEls[1].click();
  check("a preset row picks its model and effort", picked, ["anthropic", "claude-sonnet-5-5", "low"]);
  dom.restore();
} catch (e) {
  check("composer turn knobs", String(e?.stack ?? e), "no error");
}

// The usage panel on the empty session screen. Every provider's
// latest rate-limit window (utilization and reset time), a history over 7
// days, 30 days or all time (sessions, tokens, active days, peak hour,
// favourite model, a sessions per day heatmap) and the last session's
// totals, from `GET /sessions` rows alone; the start usage setting
// (default on) hides it. The server writes started_at and ended_at as unix
// seconds in a string, and the fake's fixtures may use ISO text: both parse.
try {
  const { El } = await import("./fake_dom.mjs");
  globalThis.document = { createElement: (tag) => new El(tag) };
  globalThis.location ??= { search: "", href: "http://127.0.0.1/" };
  globalThis.window ??= {};
  const { drawStartUsage, startUsageOn, setStartUsageOn, startUsageRange, setStartUsageRange, startUsageView, setStartUsageView, withLedger, recordLedger, nextMidnight, transcriptEmpty, parseTime } =
    await import("../ui/js/start-usage.js");
  const now = Date.parse("2026-10-29T12:00:00Z") / 1000;
  const secs = (iso) => String(Date.parse(iso) / 1000);
  const hour = (iso) => `${String(new Date(iso).getHours()).padStart(2, "0")}:00`;
  const rows = [
    {
      id: "old", kind: "session", started_at: "2026-10-27T10:00:00Z", ended_at: "2026-10-27T10:30:00Z",
      tokens: 900, turns: 2, cost_usd: 0.01, model: "gpt-5",
      rate_limits: { claude_code: { provider: "claude_code", window: "five_hour", utilization: 0.2, resets_at: now - 3600, status: "allowed" } },
    },
    { id: "cmd", kind: "command", parent: "last", started_at: secs("2026-10-29T11:59:00Z"), tokens: 5, cost_usd: 9, model: "gpt-5", rate_limits: {} },
    { id: "child", kind: "agent", parent: "last", started_at: secs("2026-10-29T11:58:00Z"), tokens: 5, cost_usd: 9, model: "gpt-5", rate_limits: {} },
    {
      id: "last", kind: "session", started_at: secs("2026-10-29T10:00:00Z"), ended_at: secs("2026-10-29T10:20:00Z"),
      tokens: 48210, turns: 5, cost_usd: 0.0731, model: "claude-sonnet-5",
      rate_limits: {
        claude_code: {
          provider: "claude_code", window: "five_hour", utilization: 0.62, resets_at: now + 5400,
          status: "allowed", windows: { five_hour: 0.62, seven_day: 0.31 },
        },
        anthropic: { provider: "anthropic", window: "requests", utilization: 0.4, resets_at: now + 90000, status: "allowed" },
      },
    },
    {
      id: "month", kind: "session", started_at: secs("2026-10-10T10:00:00Z"), ended_at: secs("2026-10-10T10:20:00Z"),
      tokens: 1000, turns: 1, cost_usd: null, model: "gpt-5", rate_limits: {},
    },
    { id: "ancient", kind: "session", started_at: "2026-06-01T10:00:00Z", tokens: 100, turns: 3, model: "gpt-5", rate_limits: {} },
  ];
  const memory = () => {
    const m = new Map();
    return { getItem: (k) => m.get(k) ?? null, setItem: (k, v) => m.set(k, String(v)) };
  };
  const text = (el, sel) => el.querySelectorAll(sel).map((e) => e.textContent);
  const draw = (r, extra = {}) => {
    const host = new El("div");
    const next = drawStartUsage(host, r, { on: true, now, range: "30", ...extra });
    return [host, next];
  };
  const stats = (host) => Object.fromEntries(host.querySelectorAll(".su-stat").map((s) => [s.querySelector(".su-stat-label").textContent, s.querySelector(".su-stat-value").textContent]));

  // The server's own format: a digit only string is unix seconds.
  check("unix seconds in a string", parseTime("1790000000"), 1790000000);
  check("an ISO time", parseTime("2026-10-29T12:00:00Z"), now);
  check("nothing parses to null", [parseTime(null), parseTime("soon")], [null, null]);

  // Two providers: each named once with its windows under it, utilization,
  // bar and reset time; anthropic through the settings page's own name.
  let [host] = draw(rows);
  check("two providers, the panel shows", host.hidden, false);
  check("a provider is named once per group", text(host, ".su-provider"), ["Claude Code", "Anthropic API"]);
  check("windows under their provider", text(host, ".su-window"), ["5-hour limit", "Weekly limit", "Request limit"]);
  check("utilization", text(host, ".su-pct"), ["62%", "31%", "40%"]);
  check("a reset today is a time, another day carries its weekday",
    text(host, ".su-reset").map((t) => (/^resets \d{2}:\d{2}$/.test(t) ? "time" : /^resets [A-Z][a-z]{2} \d{2}:\d{2}$/.test(t) ? "day" : t)),
    ["time", "", "day"]);
  check("the bar is the utilization", host.querySelectorAll(".su-fill").map((e) => e.style.width), ["62%", "31%", "40%"]);

  // A weekly window six or more days out names its date.
  [host] = draw([{ ...rows[3], rate_limits: { claude_code: { provider: "claude_code", window: "seven_day", utilization: 0.3, resets_at: now + 7 * 86400, status: "allowed" } } }]);
  check("a reset a week out shows a date", /^resets (\d{1,2} [A-Z][a-z]{2}|[A-Z][a-z]{2} \d{1,2}) \d{2}:\d{2}$/.test(text(host, ".su-reset")[0]), true);

  // A lifted five-hour window does not zero the weekly share.
  [host] = draw([{ ...rows[3], rate_limits: { claude_code: { provider: "claude_code", window: "five_hour", utilization: 0.9, resets_at: now - 60, status: "allowed", windows: { five_hour: 0.9, seven_day: 0.31 } } } }]);
  check("a lifted window zeroes itself alone", [text(host, ".su-window"), text(host, ".su-pct"), text(host, ".su-reset")], [["5-hour limit", "Weekly limit"], ["0%", "31%"], ["reset", ""]]);

  // A 429: rejected with no utilization still draws a row, a full red bar;
  // one whose reset passed stays as a reset row; a warning with none says
  // it is near and draws no bar; 80 percent is high without a status.
  [host] = draw([{ ...rows[3], rate_limits: { anthropic: { provider: "anthropic", window: "requests", resets_at: now + 600, status: "rejected" } } }]);
  check("a rejected limit with no utilization", [text(host, ".su-pct"), host.querySelectorAll(".su-fill").map((e) => [e.className, e.style.width])], [["limit reached"], [["su-fill su-hit", "100%"]]]);
  check("a status word is sans", host.querySelectorAll(".su-pct").map((e) => e.classList.contains("su-word")), [true]);
  [host] = draw([{ ...rows[3], rate_limits: { anthropic: { provider: "anthropic", window: "requests", resets_at: now - 600, status: "rejected" } } }]);
  check("a rejected window whose reset passed stays as a reset row", [text(host, ".su-pct"), text(host, ".su-reset")], [["0%"], ["reset"]]);
  [host] = draw([{ ...rows[3], rate_limits: { codex: { provider: "codex", window: "five_hour", status: "warning" } } }]);
  check("a warning with no utilization", [text(host, ".su-pct"), host.querySelectorAll(".su-fill").map((e) => [e.className, e.style.width])], [["near limit"], []]);
  check("a status-only warning has no bar track", [host.querySelectorAll(".su-bar").length, host.querySelectorAll(".su-bar-none").length], [0, 1]);
  [host] = draw([{ ...rows[3], rate_limits: { codex: { provider: "codex", window: "five_hour", utilization: 0.85, status: "allowed" } } }]);
  check("80 percent is high without a status", host.querySelectorAll(".su-fill").map((e) => e.className), ["su-fill su-high"]);

  // The latest report: a running session counts as now, so its 95 percent
  // beats a finished newer session's 10 percent, whatever the row format.
  const report = (u) => ({ claude_code: { provider: "claude_code", window: "five_hour", utilization: u, resets_at: now + 3600, status: "allowed" } });
  [host] = draw([
    { id: "run", kind: "session", running: true, started_at: secs("2026-10-29T08:00:00Z"), tokens: 1, rate_limits: report(0.95) },
    { id: "fin", kind: "session", started_at: secs("2026-10-29T09:00:00Z"), ended_at: secs("2026-10-29T09:10:00Z"), tokens: 1, rate_limits: report(0.1) },
  ]);
  check("a running session's report is the latest", text(host, ".su-pct"), ["95%"]);

  // History over 30 days (the default): top level sessions only (neither
  // the command nor the agent child counts), in either time format.
  [host] = draw(rows);
  check("the history has a heading and a range control", [text(host, ".su-heading"), text(host, ".su-range-button"), host.querySelectorAll(".su-range-button").map((b) => b.getAttribute("aria-pressed"))], [["History"], ["7d", "30d", "All"], ["false", "true", "false"]]);
  check("30 days", stats(host), { Sessions: "3", Messages: "8", Tokens: "50,120", "Active days": "3", "Peak hour": hour("2026-10-29T10:00:00Z"), "Favourite model": "GPT-5" });
  check("the heatmap is 30 days with a cell per active day", [host.querySelectorAll(".su-day").length, host.querySelectorAll(".su-day").filter((d) => !d.classList.contains("su-day-0")).length], [30, 3]);
  check("the heatmap says its totals and busiest day", host.querySelector(".su-days").getAttribute("aria-label").startsWith("Sessions per day over the last 30 days, 3 in all, busiest "), true);
  check("today is marked", host.querySelectorAll(".su-today").length, 1);
  check("the last cell is today", host.querySelectorAll(".su-day").at(-1).classList.contains("su-day-0"), false);
  [host] = draw(rows, { range: "7" });
  check("7 days", stats(host), { Sessions: "2", Messages: "7", Tokens: "49,120", "Active days": "2", "Peak hour": hour("2026-10-29T10:00:00Z"), "Favourite model": "Sonnet 5" });
  [host] = draw(rows, { range: "all" });
  check("all time", [stats(host).Sessions, stats(host).Messages, stats(host).Tokens, stats(host)["Active days"]], ["4", "11", "50,220", "4"]);
  const picked = [];
  [host] = draw(rows, { onRange: (r) => picked.push(r) });
  await host.querySelectorAll(".su-range-button")[0].click();
  check("the range control hands the range back", picked, ["7"]);
  check("the history says it is kept on this machine", text(host, ".su-note"), ["History is kept on this machine."]);

  // The Overview and Models toggle sits beside the range control.
  check("the view control", [text(host, ".su-view-button"), host.querySelectorAll(".su-view-button").map((b) => b.getAttribute("aria-pressed"))], [["Overview", "Models"], ["true", "false"]]);
  const viewed = [];
  [host] = draw(rows, { onView: (v) => viewed.push(v) });
  await host.querySelectorAll(".su-view-button")[1].click();
  check("the view control hands the view back", viewed, ["models"]);
  // Models: a table per model for the range, biggest tokens first, with
  // each model's share of the range's tokens (a child's spend counts).
  const models = (h) => h.querySelectorAll(".su-model-row").map((r) => r.children.map((c) => c.textContent));
  [host] = draw(rows, { view: "models" });
  check("models, 30 days", [host.querySelector(".su-model-head").children.map((c) => c.textContent), models(host), host.querySelectorAll(".su-stat").length], [["Model", "Sessions", "Tokens", "Share"], [["Sonnet 5", "1", "48,210", "96%"], ["GPT-5", "2", "1,910", "4%"]], 0]);
  [host] = draw(rows, { view: "models", range: "all" });
  check("models, all time", models(host).map((r) => r.slice(0, 3)), [["Sonnet 5", "1", "48,210"], ["GPT-5", "3", "2,010"]]);
  const viewStore = memory();
  check("the view defaults to the overview", startUsageView(viewStore), "overview");
  setStartUsageView("models", viewStore);
  check("the view is remembered", startUsageView(viewStore), "models");

  // The range and the heatmap count the same calendar days: 7d is today and
  // the six days before, 30d today and the 29 before.
  const dayRows = [0, 6, 7, 29, 30].map((ago) => ({ id: `d${ago}`, kind: "session", started_at: secs(new Date(now * 1000 - ago * 86400000).toISOString()), turns: 1, tokens: 10, model: "gpt-5", rate_limits: {} }));
  const heat = (r) => {
    const h = draw(dayRows, { range: r })[0];
    return [stats(h).Sessions, stats(h)["Active days"], h.querySelectorAll(".su-day").filter((d) => !d.classList.contains("su-day-0")).length];
  };
  check("7 days is 7 calendar days", heat("7").slice(0, 2), ["2", "2"]);
  check("30 days is the heatmap's 30 days", heat("30"), ["4", "4", 4]);

  // The ledger keeps a session's day once the server stops listing it.
  const ledgerStore = memory();
  const seen = withLedger(rows, now, ledgerStore);
  const before = stats(draw(seen)[0]);
  // Writes are counted: painting merges without writing, a flush writes
  // once, and seeing the same rows again writes nothing more.
  let stored = 0;
  const writing = { items: new Map(), getItem(k) { return this.items.get(k) ?? null; }, setItem(k, v) { stored += 1; this.items.set(k, v); } };
  for (let i = 0; i < 50; i += 1) withLedger(rows.map((r) => ({ ...r, tokens: (r.tokens || 0) + i })), now, writing);
  check("a burst of paints writes nothing", stored, 0);
  recordLedger(rows, now, writing);
  check("the flush writes once", stored, 1);
  recordLedger(rows, now, writing);
  withLedger(rows, now, writing);
  check("seeing the same rows again writes nothing more", stored, 1);
  const afterDelete = withLedger(rows.filter((r) => r.id !== "last" && r.id !== "cmd"), now, ledgerStore);
  const after = stats(draw(afterDelete)[0]);
  check("a deleted session keeps its totals", after, before);
  check("a deleted session is a row of its own", afterDelete.filter((r) => r.id === "last").map((r) => [r.kind, r.tokens, r.turns]), [["session", 48210, 5]]);
  check("a store that throws leaves the rows as they are", withLedger(rows, now, { getItem() { throw new Error("blocked"); } }), rows);
  const stale = memory();
  withLedger([{ id: "x", kind: "session", started_at: secs("2025-01-01T00:00:00Z"), tokens: 1 }], Date.parse("2025-01-01T00:00:00Z") / 1000, stale);
  check("entries older than 400 days are dropped", withLedger([], now, stale), []);

  // A stored ledger that is damaged is read as far as it can be, never thrown on.
  const given = (raw) => ({ getItem: () => raw, setItem(_k, v) { this.last = v; } });
  const nullEntry = given(JSON.stringify({ v: 1, s: { ses_gone: null } }));
  check("a null ledger entry is dropped", withLedger([], now, nullEntry), []);
  check("a corrupt ledger reads as empty", withLedger(rows, now, given("{not json")).length, rows.length);
  check("an entry with no finite time is dropped", withLedger([], now, given(JSON.stringify({ v: 1, s: { x: { t: "soon" }, y: [] } }))), []);
  const array = given(JSON.stringify({ v: 1, s: [] }));
  recordLedger(rows, now, array);
  check("an array where the entries go is replaced by an object", Array.isArray(JSON.parse(array.last).s), false);
  const refusing = { getItem: () => null, setItem() { throw new Error("full"); } };
  recordLedger(rows, now, refusing);
  check("a store that refuses a write keeps the rows", withLedger(rows, now, refusing), rows);
  // Damage is dropped one entry at a time, and a corrupt ledger is repaired
  // by the next write.
  const mixed = given(JSON.stringify({ v: 1, s: { gone: null, kept: { t: now - 86400, tokens: 5, turns: 1, model: "gpt-5", top: true } } }));
  check("a null entry beside a good one keeps the good one", withLedger([], now, mixed).map((r) => r.id), ["kept"]);
  const corrupt = given("{not json");
  recordLedger(rows, now, corrupt);
  check("a corrupt ledger is rewritten whole by the next write", JSON.parse(corrupt.last).v, 1);

  // A live row older than 400 days is never written, so seeing it again
  // writes nothing.
  let writes = 0;
  const counting = { getItem: () => null, setItem() { writes += 1; } };
  const ancientRows = [{ id: "old1", kind: "session", started_at: secs("2024-01-01T00:00:00Z"), tokens: 5, turns: 1, model: "gpt-5", rate_limits: {} }];
  recordLedger(ancientRows, now, counting);
  recordLedger(ancientRows, now, counting);
  check("an old live row writes nothing", writes, 0);

  // Recording alone writes the entries and builds no rows.
  const recorded = memory();
  recordLedger(rows, now, recorded);
  check("recording writes the ledger", Object.keys(JSON.parse(recorded.getItem("omnix:usage-ledger")).s).sort(), ["child", "cmd", "last", "month", "old", "ancient"].sort());
  // The heatmap titles: singular for one day ago.
  check("the day tooltips", draw(rows)[0].querySelectorAll(".su-day").slice(-3).map((d) => d.title.replace(/^\d+ sessions?, /, "")), ["2 days ago", "1 day ago", "today"]);

  // A row grows and then disappears: the ledger holds the last totals it saw.
  const grown = memory();
  withLedger([{ id: "g", kind: "session", started_at: secs("2026-10-29T10:00:00Z"), tokens: 100, turns: 1, model: "gpt-5", rate_limits: {} }], now, grown);
  withLedger([{ id: "g", kind: "session", started_at: secs("2026-10-29T10:00:00Z"), tokens: 9000, turns: 7, model: "gpt-5", rate_limits: {} }], now, grown);
  check("a row that grew then went keeps its last totals", withLedger([], now, grown).map((r) => [r.tokens, r.turns]), [[9000, 7]]);

  // Shares are whole percents that add up to 100.
  const equal = (n) => Array.from({ length: n }, (_, i) => ({ id: `e${i}`, kind: "session", started_at: secs("2026-10-29T10:00:00Z"), tokens: 1000, turns: 1, model: `model-${i}`, rate_limits: {} }));
  const shares = (n) => models(draw(equal(n), { view: "models" })[0]).map((r) => Number(r[3].replace("%", "")));
  const shares_of = (r) => models(draw(r, { view: "models" })[0]).reduce((n, row) => n + Number(row[3].replace("%", "")), 0);
  check("three equal models share 100", shares(3).reduce((a, b) => a + b, 0), 100);
  check("six equal models share 100", shares(6).reduce((a, b) => a + b, 0), 100);
  check("the extra percents go in table order", shares(3), [34, 33, 33]);
  const lopsided = [equal(1)[0], { ...equal(1)[0], id: "big", tokens: 84000, model: "big" }, { ...equal(1)[0], id: "mid", tokens: 15000, model: "mid" }, { ...equal(1)[0], id: "tiny", tokens: 4, model: "tiny" }];
  check("uneven shares add up", shares_of(lopsided), 100);

  // A row dated ahead is never the last session.
  [host] = draw([...rows, { id: "later", kind: "session", started_at: secs("2026-11-09T10:00:00Z"), tokens: 5, turns: 1, model: "gpt-5", rate_limits: {} }]);
  check("a row dated ahead is not the last session", text(host, ".su-total")[1], "48,210 tokens");

  // One storage's ledger is not another's.
  const one = memory();
  const two = memory();
  withLedger(rows, now, one);
  check("a ledger belongs to its own storage", withLedger([], now, two), []);

  // After the newest session is deleted, the last session is the newest one
  // still listed, with its cost: the ledger's row is not a candidate.
  const orphan = memory();
  withLedger(rows, now, orphan);
  [host] = draw(withLedger(rows.filter((r) => r.id !== "last"), now, orphan));
  check("a deleted session is not the last session", text(host, ".su-total"), ["Last session", "900 tokens", "$0.0100"]);

  // A row with no model is a table row of its own, so the shares add up.
  const unnamed = [
    { id: "n1", kind: "session", started_at: secs("2026-10-29T10:00:00Z"), tokens: 1000, turns: 1, model: "gpt-5", rate_limits: {} },
    { id: "n2", kind: "session", started_at: secs("2026-10-29T09:00:00Z"), tokens: 1000, turns: 1, rate_limits: {} },
  ];
  [host] = draw(unnamed, { view: "models" });
  check("a row with no model is Unknown model", models(host), [["GPT-5", "1", "1,000", "50%"], ["Unknown model", "1", "1,000", "50%"]]);
  check("the unknown model is not the favourite", stats(draw(unnamed)[0])["Favourite model"], "GPT-5");
  const table = draw(unnamed, { view: "models" })[0].querySelector(".su-models");
  check("the table is named and its headers scoped", [table.getAttribute("aria-label"), table.querySelector(".su-model-head").children.map((c) => c.getAttribute("scope"))], ["Usage by model", ["col", "col", "col", "col"]]);

  // A row dated ahead counts as today, so Sessions is the heatmap's total.
  const ahead = [...rows, { id: "future", kind: "session", started_at: secs("2026-11-05T10:00:00Z"), tokens: 1, turns: 1, model: "gpt-5", rate_limits: {} }];
  [host] = draw(ahead);
  check("a future dated row counts as today", [stats(host).Sessions, host.querySelector(".su-days").getAttribute("aria-label").includes(`${stats(host).Sessions} in all`)], ["4", true]);

  // The day rolls over at the next local midnight.
  const midnight = nextMidnight(now);
  check("the next midnight is local, ahead and within a day", [midnight > now, midnight - now <= 25 * 3600, new Date(midnight * 1000).getHours()], [true, true, 0]);
  // A redraw of an unchanged view keeps the nodes, and a changed one keeps
  // the focus on the range button that had it.
  const kept = new El("div");
  drawStartUsage(kept, rows, { on: true, now, range: "30" });
  const first = kept.children[0];
  drawStartUsage(kept, rows, { on: true, now, range: "30" });
  check("an unchanged view is not rebuilt", kept.children[0] === first, true);
  El.prototype.focus = function () {
    globalThis.document.activeElement = this;
  };
  globalThis.document.activeElement = kept.querySelectorAll(".su-range-button")[2];
  drawStartUsage(kept, rows, { on: true, now, range: "all" });
  check("a redraw keeps focus on the pressed range", [globalThis.document.activeElement?.dataset?.range, kept.contains(globalThis.document.activeElement)], ["all", true]);
  delete El.prototype.focus;
  globalThis.document.activeElement = null;
  check("last session totals", text(draw(rows)[0], ".su-total"), ["Last session", "48,210 tokens", "$0.0731"]);

  // Zero providers: history and totals alone; nothing with no session.
  [host] = draw(rows.map((r) => ({ ...r, rate_limits: {} })));
  check("zero providers, no usage rows", [host.hidden, host.querySelectorAll(".su-row").length, host.querySelectorAll(".su-stat").length], [false, 0, 6]);
  [host] = draw([]);
  check("no rows, hidden and empty", [host.hidden, host.children.length], [true, 0]);
  [host] = draw([{ ...rows[3], cost_usd: null, rate_limits: {} }]);
  check("no cost, no cost line", text(host, ".su-total"), ["Last session", "48,210 tokens"]);

  // The next reset to come is read from each provider's latest report
  // only: the older session's nearer reset is not the one repainted at.
  check("the next reset", draw([
    { id: "new", kind: "session", started_at: secs("2026-10-29T09:00:00Z"), ended_at: secs("2026-10-29T09:10:00Z"), tokens: 1, rate_limits: { claude_code: { provider: "claude_code", window: "five_hour", utilization: 0.5, resets_at: now + 7200, status: "allowed" } } },
    { id: "older", kind: "session", started_at: secs("2026-10-28T09:00:00Z"), ended_at: secs("2026-10-28T09:10:00Z"), tokens: 1, rate_limits: { claude_code: { provider: "claude_code", window: "five_hour", utilization: 0.5, resets_at: now + 100, status: "allowed" } } },
  ])[1], now + 7200);

  // The setting off hides the panel and draws nothing.
  [host] = draw(rows, { on: false });
  check("setting off, hidden and empty", [host.hidden, host.children.length], [true, 0]);
  const store = memory();
  check("default on", startUsageOn(store), true);
  setStartUsageOn(false, store);
  check("stored off", startUsageOn(store), false);
  setStartUsageOn(true, store);
  check("stored on", startUsageOn(store), true);
  check("a store that throws reads on", startUsageOn({ getItem() { throw new Error("blocked"); } }), true);
  check("the range defaults to 30 days", startUsageRange(store), "30");
  setStartUsageRange("7", store);
  check("the range is remembered", startUsageRange(store), "7");
  setStartUsageRange("bogus", store);
  check("a bogus range reads 30 days", startUsageRange(store), "30");

  // A session that has drawn nothing is empty though the plugin chat slot
  // is always mounted in it; a plugin's drawn chat slot is content.
  const transcript = new El("div");
  const chat = new El("div");
  chat.className = "plugin-chat";
  const chatEmpty = new El("div");
  const chatEnd = new El("div");
  chat.append(chatEmpty, chatEnd);
  transcript.appendChild(chat);
  check("a fresh session (only the chat slot) is empty", transcript.children.length === 1 && transcriptEmpty(transcript), true);
  const slot = new El("div");
  slot.className = "plugin-chat-slot";
  chatEnd.appendChild(slot);
  check("a plugin's end slot is not content", transcriptEmpty(transcript), true);
  slot.remove();
  chatEmpty.appendChild(slot);
  check("a plugin's empty-state slot is content", transcriptEmpty(transcript), false);
  slot.remove();
  const line = new El("div");
  line.className = "line";
  transcript.insertBefore(line, chat);
  check("a drawn item makes it not empty", transcriptEmpty(transcript), false);
  delete globalThis.document;
} catch (e) {
  check("the usage panel", String(e), "no error");
}

// The terminal's own cases (`tui/resume_warning.rs`
// reads the same file), so the two clients ask on the same rows.
try {
  const { resumeFresh } = await import("../ui/js/resume.js");
  const { readFileSync } = await import("node:fs");
  const cases = JSON.parse(readFileSync(new URL("../../omnix/src/tui/resume_warning_cases.json", import.meta.url), "utf8"));
  for (const c of cases) {
    check(`resume-warning: ${c.name}`, resumeFresh(c.row, c.now), c.fresh);
  }
} catch (e) {
  check("resume-warning: the shared cases", String(e), "no error");
}

// The repository filter's shared cases (the terminal's
// `/sessions <repo>` reads the same file), the sidebar narrowing by it, and
// the search's `project`.
try {
  const { repoMatches, repoSearchScope, Sidebar } = await import("../ui/js/sidebar.js");
  const { readFileSync } = await import("node:fs");
  const cases = JSON.parse(readFileSync(new URL("../../omnix/src/tui/repo_filter_cases.json", import.meta.url), "utf8"));
  for (const c of cases) {
    check(`repo-filter: ${c.name}`, repoMatches(c.row, c.filter), c.matches);
  }
  const rows = [
    { id: "a1", cwd: "C:/work/alpha", title: "A one" },
    { id: "a2", cwd: "C:/work/alpha/.omnix/worktrees/a2", worktree: { repo: "C:/work/alpha", path: "C:/work/alpha/.omnix/worktrees/a2" }, title: "A two" },
    { id: "b1", cwd: "C:/work/beta", title: "B one" },
  ];
  check("repo-filter: no filter asks for no project", repoSearchScope(rows, ""), { project: null, cwds: null, ids: null });
  const one = repoSearchScope([rows[0], rows[2]], "beta");
  check("repo-filter: one folder is the project", [one.project, [...one.ids]], ["C:/work/beta", ["b1"]]);
  const two = repoSearchScope(rows, "alpha");
  check("repo-filter: two folders in one repository name no project", [two.project, [...two.ids].sort()], [null, ["a1", "a2"]]);
  const { streamDom, Node } = await import("./perf_fixtures.mjs");
  const dom = streamDom();
  globalThis.CSS ??= { escape: (s) => s };
  const asked = [];
  const side = new Sidebar(dom.body.appendChild(new Node("aside")), {
    onSearch: async (q, limit, project) => {
      asked.push([q, limit, project ?? null]);
      return { hits: [{ session: "a1" }, { session: "b1" }] };
    },
  });
  side.setRows(rows);
  const ids = () => side.el.querySelectorAll(".session-row").map((b) => b.dataset.id).sort();
  check("repo-filter: with no filter every row shows", ids(), ["a1", "a2", "b1"]);
  side.repoFilter = "alpha";
  side.render();
  check("repo-filter: the sidebar narrows to the repository, a worktree under it", ids(), ["a1", "a2"]);
  side.repoFilter = "beta";
  side.render();
  const hits = await side.searchScoped("words");
  check("repo-filter: the search passes the folder as project", asked.at(-1), ["words", 50, "C:/work/beta"]);
  check("repo-filter: only the filtered sessions' hits stay", hits.hits.map((h) => h.session), ["b1"]);
  side.repoFilter = "";
  await side.searchScoped("all");
  check("repo-filter: no filter, no project", asked.at(-1), ["all", 50, null]);
  side.repoFilter = "alpha";
  const wide = await side.searchScoped("alpha words");
  check("repo-filter: two folders ask one project each", asked.slice(-2), [["alpha words", 50, "C:/work/alpha"], ["alpha words", 50, "C:/work/alpha/.omnix/worktrees/a2"]]);
  check("repo-filter: the merged hits keep the matching sessions', newest first", wide.hits.map((h) => h.session), ["a1", "a1"]);
  // One folder failing leaves the others' hits and names itself; all failing
  // is a failed search.
  const flaky = new Sidebar(dom.body.appendChild(new Node("aside")), {
    onSearch: async (q, limit, project) => {
      if (project.endsWith("a2")) throw new Error("down");
      return { hits: [{ session: "a1", at: 1 }] };
    },
  });
  flaky.setRows(rows);
  flaky.repoFilter = "alpha";
  const part = await flaky.searchScoped("x");
  check("repo-filter: a failing folder keeps the others' hits and is named", [part.hits.length, part.failed], [1, ["C:/work/alpha/.omnix/worktrees/a2"]]);
  flaky.cb.onSearch = async () => {
    throw new Error("down");
  };
  let all = "";
  try {
    await flaky.searchScoped("x");
  } catch (e) {
    all = String(e.message);
  }
  check("repo-filter: every folder failing is a failed search", all, "down");
  // Past five folders (or a matching session with none) the search is the
  // one unscoped request for the most hits.
  side.setRows(Array.from({ length: 6 }, (_, i) => ({ id: `w${i}`, cwd: `C:/many/p${i}`, title: `W${i}` })));
  side.repoFilter = "many";
  await side.searchScoped("many words");
  check("repo-filter: past five folders the search is unscoped and wide", asked.at(-1), ["many words", 200, null]);
  side.setRows(rows);
  side.repoFilter = "alpha";
  // A child agent follows its root: a filter matching nothing draws no
  // project header, and the empty state says so.
  side.setRows([...rows, { id: "c1", parent: "a1", cwd: "C:/work/alpha", title: "Child" }, { id: "c2", parent: "b1", cwd: "C:/work/beta", title: "Child B" }]);
  side.repoFilter = "beta";
  side.render();
  check("repo-filter: a child row follows its root's repository", side.filteredRows().map((r) => r.id).sort(), ["b1", "c2"]);
  side.repoFilter = "nowhere";
  side.render();
  check("repo-filter: a filter that matches no repository draws no project and says so",
    [side.el.querySelectorAll(".project-header").length, side.el.querySelector(".sessions-empty")?.textContent],
    [0, "No session in that repository"]);
  dom.restore();
} catch (e) {
  check("repo-filter: the cases", String(e), "no error");
}

// The doctor's last sweep line, the terminal's cases.
try {
  const { retentionLine } = await import("../ui/js/settings-panes.js");
  const { readFileSync } = await import("node:fs");
  const cases = JSON.parse(readFileSync(new URL("../../omnix/src/tui/retention_line_cases.json", import.meta.url), "utf8"));
  for (const c of cases) {
    check(`retention-line: ${c.name}`, retentionLine(c.retention === "absent" ? undefined : c.retention), c.line);
  }
} catch (e) {
  check("retention-line: the shared cases", String(e), "no error");
}

// `/slot`'s arguments parse as the terminal's shared
// cases say, and the composer's `/slot` forms make one slots call each:
// `/slot 3 set hello` then `/slot 3` puts `hello` in the field unsent, the
// menu lists the ten, a refusal says the server's words.
try {
  globalThis.location ??= { search: "" };
  globalThis.window ??= {};
  const { readFileSync } = await import("node:fs");
  const { parseSlot, slotLabel } = await import("../ui/js/composer.js");
  const cases = JSON.parse(readFileSync(new URL("../../omnix/src/tui/slot_cases.json", import.meta.url), "utf8"));
  check("slot: the shared cases are there", cases.length >= 10, true);
  for (const c of cases) {
    check(`slot: ${c.name}`, parseSlot(c.args), c.ask ?? { error: c.error });
  }
  check("slot: a row's label", [
    slotLabel({ n: 3, text: "hello\nmore" }),
    slotLabel({ n: 1, text: "" }),
    slotLabel({ n: 2, text: "x".repeat(61) }),
  ], ["3  hello", "1  <empty>", `2  ${"x".repeat(60)}…`]);

  const { streamDom } = await import("./perf_fixtures.mjs");
  const dom = streamDom();
  const { Composer } = await import("../ui/js/composer.js");
  const notices = [];
  const sent = [];
  const c = new Composer(document.createElement("div"), {
    onNotice: (t) => notices.push(t),
    onSend: (t) => sent.push(t),
  });
  const held = Array.from({ length: 10 }, (_, i) => ({ n: i + 1, text: "", name: null }));
  const calls = [];
  const answer = () => ({ slots: held.map((s) => ({ ...s })) });
  c.slotApi = {
    slots: async () => (calls.push(["GET"]), answer()),
    setSlot: async (n, text) => {
      calls.push(["PUT", n, text]);
      held[n - 1] = { n, text, name: null };
      return answer();
    },
    clearSlot: async (n) => {
      calls.push(["DELETE", n]);
      held[n - 1] = { n, text: "", name: null };
      return answer();
    },
  };
  c.input.value = "";
  await c.runSlot("3 set hello");
  check("slot: set stores it and says so", [calls.at(-1), notices.at(-1), c.input.value], [["PUT", 3, "hello"], "Slot 3 saved", ""]);
  await c.runSlot("3");
  check("slot: /slot 3 puts hello in the field, unsent", [c.input.value, notices.at(-1), sent.length], ["hello", "Slot 3 is in the composer", 0]);
  c.input.value = "";
  await c.runSlot("5");
  check("slot: an empty slot says so", [c.input.value, notices.at(-1)], ["", "Slot 5 is empty; /slot 5 set <text> stores one"]);
  await c.runSlot("");
  const rows = [...c.slashMenuEl.querySelectorAll(".slash-row")].map((r) => r.querySelector(".slash-name").textContent);
  check("slot: the menu lists the ten", [c.slashOpen, rows.length, rows[0], rows[2], rows[9]], [true, 10, "1  <empty>", "3  hello", "10  <empty>"]);
  c.slashSelected = 2;
  c.runSlashSelected();
  check("slot: a pick puts the slot in the field", [c.input.value, c.slashOpen], ["hello", false]);
  c.input.value = "";
  await c.runSlot("3 clear");
  check("slot: clear empties it", [calls.at(-1), notices.at(-1), held[2].text], [["DELETE", 3], "Slot 3 cleared", ""]);
  await c.runSlot("11");
  check("slot: a bad form is the usage, no call", [notices.at(-1), calls.length], ["/slot [n] [set <text>|clear], n from 1 to 10", 5]);
  c.slotApi.setSlot = async () => {
    const err = new Error("PUT /slots/1: 400");
    err.reason = "a slot's text is empty";
    throw err;
  };
  await c.runSlot("1 set x");
  check("slot: a refusal says the server's words", notices.at(-1), "slot: a slot's text is empty");
  // Typed whole and sent, the line runs as the command, never as a message.
  let ran = null;
  c.runSlot = async (args) => { ran = args; };
  c.input.value = "/slot 4 set\nfirst\nsecond";
  check("slot: the send path takes the command", [c.takeCoreSlash(), ran, c.input.value], [true, "4 set\nfirst\nsecond", ""]);
  dom.restore();
} catch (e) {
  check("slot: the composer's /slot", String(e?.stack ?? e), "no error");
}

if (failures > 0) {
  console.error(`${failures} failure(s)`);
  process.exit(1);
}
console.log("all diff cases passed");

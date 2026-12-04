// Counts what the hot paths cost under the fake DOM, the
// numbers docs/omnix-desktop.md records. Run from
// apps/omnix-desktop: `node dev/perf_ui.mjs [--ui <dir of ui/js>]`; `--ui`
// points it at another tree's ui/js (an older commit's, to read a before
// number). Exits nonzero when the storm misses its budget.

import { pathToFileURL } from "node:url";
import { resolve } from "node:path";
import { streamDom, markdownReply, rightcolRows, cardColumn } from "./perf_fixtures.mjs";

// The storm's main thread budget: 100,000 deltas in one burst settle
// inside it (the DeepSeek harness's own acceptance bar).
export const STORM_BUDGET_MS = 250;

const at = process.argv.indexOf("--ui");
const ui = at > 0 ? pathToFileURL(resolve(process.argv[at + 1])).href + "/" : new URL("../ui/js/", import.meta.url).href;
const out = {};
// `n` session rows over six folders, newest first.
const sidebarRows = (n) => Array.from({ length: n }, (_, i) => ({
  id: `s${i}`, title: `Session ${i}`, cwd: `C:/p${i % 6}`, updated_at: 1000 - i, running: false, awaiting: false,
}));
// The fake page clock moves only with frames; wall time is read here.
const wall = performance.now.bind(performance);

// 1. Streaming: 2000 deltas of a 40 KB reply, a frame every 20 deltas.
{
  const dom = streamDom();
  const mod = await import(`${ui}transcript.js`);
  const scans = mod.markdownScans ?? { calls: NaN, lines: NaN };
  const reply = markdownReply(40_000);
  const t = dom.transcript(mod.Transcript);
  const [c0, l0, e0] = [scans.calls, scans.lines, dom.created];
  const started = wall();
  let frames = 0;
  for (let i = 0; i < 2000; i += 1) {
    t.apply("text.delta", { text: reply.slice(Math.round((i * reply.length) / 2000), Math.round(((i + 1) * reply.length) / 2000)) });
    if ((i + 1) % 20 === 0) frames += dom.frame();
  }
  dom.frame();
  t.finishPartial();
  out.stream = {
    deltas: 2000,
    frames,
    parse_calls: scans.calls - c0,
    lines_parsed: scans.lines - l0,
    elements_created: dom.created - e0,
    most_frame_callbacks_queued: dom.maxQueued,
    ms: Math.round(wall() - started),
  };
  dom.restore();
}

// 1b. The storm: 100,000 deltas in one burst, then the frame and the end.
{
  const dom = streamDom();
  const mod = await import(`${ui}transcript.js`);
  const t = dom.transcript(mod.Transcript);
  const reply = markdownReply(400_000);
  const n = 100_000;
  const started = wall();
  let sent = 0;
  for (let i = 0; i < n; i += 1, sent += 1) {
    // A tree that parses per delta is quadratic here: stop it at 10 s.
    if (i % 1000 === 0 && wall() - started > 10_000) break;
    t.apply("text.delta", { text: reply.slice(Math.round((i * reply.length) / n), Math.round(((i + 1) * reply.length) / n)) });
  }
  dom.frame();
  t.finishPartial();
  const ms = wall() - started;
  out.storm = { deltas: sent, chars: reply.length, ms: Math.round(ms), budget_ms: STORM_BUDGET_MS, ok: ms < STORM_BUDGET_MS };
  dom.restore();
}

// 2. A session switch: a 500 item log (167 messages) replayed, and the
// sidebar's selection moved over 60 rows.
{
  const dom = streamDom();
  const mod = await import(`${ui}transcript.js`);
  const t = dom.transcript(mod.Transcript);
  const e0 = dom.created;
  const started = wall();
  t.resetSession("s");
  t.beginReplay?.();
  for (let n = 0; n < 500; n += 1) {
    const turn = Math.floor(n / 3);
    const [item, data] = [
      ["user", { text: `question ${turn}` }],
      ["text.delta", { text: `Answer **${turn}** with \`code\` and prose.` }],
      ["turn.done", { stop: { type: "end_turn" } }],
    ][n % 3];
    t.apply(item, data);
  }
  t.endReplay?.();
  const ms = wall() - started;
  const queued = dom.state.queue.length;
  dom.frame();
  const count = (el) => 1 + el.children.reduce((sum, c) => sum + count(c), 0);
  out.switch = {
    items: 500,
    elements_created: dom.created - e0,
    transcript_nodes_on_page: count(t.container) - 1,
    frame_callbacks_queued: queued,
    ms: Math.round(ms),
  };

  const { Sidebar } = await import(`${ui}sidebar.js`);
  globalThis.CSS = { escape: (s) => s };
  const side = new Sidebar(dom.body.appendChild(new (dom.body.constructor)("aside")));
  side.setRows(sidebarRows(60));
  const s0 = dom.created;
  for (let i = 0; i < 10; i += 1) side.select(`s${i % 6}`);
  out.switch.sidebar_elements_per_select = (dom.created - s0) / 10;
  dom.restore();
}

// 3. The right column: ten firehose rows of unrelated sessions over three
// running cards and twenty finished ones.
{
  const dom = streamDom();
  globalThis.CSS = { escape: (s) => s };
  const { RightColumn } = await import(`${ui}rightcol.js`);
  const { col, timers, restore } = cardColumn(RightColumn);
  col.setSessions(rightcolRows(0), "a");
  const first = [...col.bgListEl.children];
  const e0 = dom.created;
  for (let i = 1; i <= 10; i += 1) col.setSessions(rightcolRows(i), "a");
  out.rightcol = {
    events: 10,
    elements_created: dom.created - e0,
    running_cards_kept: col.bgListEl.children.filter((c, i) => c === first[i]).length,
    done_list_nodes_while_hidden: col.bgDoneListEl.children.length,
    intervals_alive: timers.size,
  };
  restore();
  dom.restore();
}

console.log(JSON.stringify(out, null, 2));
if (!out.storm.ok) process.exit(1);

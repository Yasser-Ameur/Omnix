// What the desktop draws for a mod (ui/js/mods.js and
// ui/js/settings-mods.js), from the frames the server sends. Run with
// `node dev/mods_test.mjs` from apps/omnix-desktop, in dev mode against a
// fetch that records every request.

import { El, FakeMutationObserver } from "./fake_dom.mjs";

globalThis.location = { search: "?port=1&token=t" };
globalThis.window = {};
const text = (t) => Object.assign(new El("#text"), { ownText: t });
globalThis.document = { createElement: (tag) => new El(tag), createTextNode: text, querySelector: () => null };
console.error = () => {};

const sent = [];
let answer = () => ({ status: 200, body: "{}" });
globalThis.fetch = async (url, init = {}) => {
  const path = String(url).replace(/^http:\/\/127\.0\.0\.1:1/, "");
  sent.push({ method: init.method, path, body: init.body ? JSON.parse(init.body) : null });
  const { status, body } = answer(path, init);
  return { ok: status < 300, status, text: async () => body };
};

const { installMods, modSlashRows, modsSessionChanged, onModFrame, renderTree } = await import("../ui/js/mods.js");
const { renderMods } = await import("../ui/js/settings-mods.js");

let failures = 0;
function check(name, actual, expected) {
  const a = JSON.stringify(actual);
  const e = JSON.stringify(expected);
  if (a !== e) {
    failures += 1;
    console.log(`FAIL ${name}: got ${a}, want ${e}`);
  } else {
    console.log(`ok   ${name}`);
  }
}

const settle = () => new Promise((r) => setTimeout(r, 0));

const BAND = {
  type: "Box",
  props: {},
  children: [
    { type: "Text", props: { dimColor: true }, children: ["Last turn: ", "3", "s "] },
    { type: "Button", props: { key: "hide", label: "Hide", onPress: { mod: "band", handle: 7 } }, children: [] },
  ],
};

// A tree, one element per DOM node; a press posts the handle.
{
  const el = renderTree(BAND, { mod: "band", requestId: "s1" }, globalThis.document);
  check("a Box is a flex row", [el.tag, el.className, el.style.display, el.style.flexDirection], ["div", "mods-box", "flex", "row"]);
  check("a dim Text", [el.children[0].className, el.children[0].textContent], ["mods-text mods-dim", "Last turn: 3s "]);
  check("a Button", [el.children[1].tag, el.children[1].textContent], ["button", "Hide"]);
  sent.length = 0;
  await el.children[1].click();
  await settle();
  check("a press posts the handle", sent, [
    { method: "POST", path: "/mods/band/ui/press", body: { requestId: "s1", element: 7, surface: "desktop" } },
  ]);
}

// An input submits its value, a select its choice.
{
  const tree = {
    type: "Box",
    props: { flexDirection: "column", gap: 1, borderStyle: "round" },
    children: [
      { type: "Input", props: { key: "q", label: "Ask", onSubmit: { mod: "m", handle: 2 } }, children: [] },
      { type: "Select", props: { key: "s", options: [{ value: "a", label: "A" }, { value: "b", label: "B" }], onSelect: { mod: "m", handle: 3 } }, children: [] },
    ],
  };
  const el = renderTree(tree, { mod: "m", requestId: "p" }, globalThis.document);
  check("a column with a gap and a round border", [el.style.flexDirection, el.style.gap, el.style.borderRadius], ["column", "8px", "var(--radius)"]);
  const input = el.children[0].children.find((c) => c.tag === "input");
  input.value = "hello";
  sent.length = 0;
  await input.dispatch("keydown", { key: "Enter" });
  const select = el.children[1].children.find((c) => c.tag === "select");
  select.value = "b";
  await select.dispatch("change");
  await settle();
  check("input and select post", sent.map((s) => [s.path, s.body.value, s.body.kind ?? null]), [
    ["/mods/m/ui/input", "hello", "submit"],
    ["/mods/m/ui/select", "b", null],
  ]);
}

// The page: a pane in the right column, the band above the composer for
// the session on screen, statuses under it, a toast in the notices.
{
  const main = new El("main");
  const composer = new El("div");
  main.append(composer);
  const rightcol = new El("aside");
  const transcript = new El("div");
  const toasts = [];
  const removed = [];
  const links = [];
  let active = "s1";
  let opened = 0;
  installMods({
    rightcol,
    composer,
    transcript,
    notices: { add: (n) => (toasts.push(n), n), remove: (n) => removed.push(n) },
    session: () => active,
    openColumn: () => (opened += 1),
    openLink: (href) => links.push(href),
    markdown: (text) => Object.assign(new El("div"), { className: "md-rendered", ownText: `md:${text}` }),
    document: globalThis.document,
  });
  const [band, , status] = main.children;
  check("the band sits above the composer, the status under it", [band.className, main.children[1] === composer, status.className], ["mods-band", true, "mods-status"]);

  onModFrame("mod.ui", { mod: "calls", component: "Pane", requestId: "tool-calls", surface: "desktop", props: { title: "Tool calls" }, tree: { type: "Box", props: { flexDirection: "column" }, children: [{ type: "Text", props: {}, children: ["2 calls"] }] } });
  const panes = rightcol.children[0];
  const card = panes.children[0];
  check("a pane is a right column card", [card.className, card.children[0].children[0].textContent, card.children[1].textContent], ["rightcol-panel mods-pane", "Tool calls", "2 calls"]);
  check("a pane opens the column", opened, 1);
  // Its close control is the person's close.
  sent.length = 0;
  await card.querySelector(".panel-close").click();
  await settle();
  check("the close control posts a close", sent[0], { method: "POST", path: "/mods/calls/ui/close", body: { id: "tool-calls" } });
  // Another mod's pane of the same id is a card of its own.
  onModFrame("mod.ui", { mod: "other", component: "Pane", requestId: "tool-calls", props: { title: "Other" }, tree: { type: "Text", props: {}, children: ["x"] } });
  check("two mods' panes of one id are two cards", panes.children.map((c) => c.dataset.mod), ["calls", "other"]);
  onModFrame("mod.ui", { mod: "other", component: "Pane", requestId: "tool-calls", tree: null, closed: true });
  check("closing one leaves the other", panes.children.map((c) => c.dataset.mod), ["calls"]);

  onModFrame("mod.ui", { mod: "band", component: "AbovePrompt", requestId: "s1", session: "s1", props: {}, tree: BAND });
  check("the band of the session on screen", [band.hidden, band.textContent], [false, "Last turn: 3s Hide"]);
  active = "s2";
  modsSessionChanged();
  check("another session has no band", band.hidden, true);
  active = "s1";
  modsSessionChanged();

  onModFrame("mod.status", { mod: "calls", text: "watching" });
  check("a status line", [status.hidden, status.textContent], [false, "calls: watching"]);
  onModFrame("mod.status", { mod: "elsewhere", session: "s2", text: "busy" });
  check("another session's status stays there", status.textContent, "calls: watching");
  onModFrame("mod.status", { mod: "elsewhere", text: null });
  onModFrame("mod.status", { mod: "calls", text: null });
  check("a cleared status", status.hidden, true);

  onModFrame("mod.toast", { mod: "band", session: "s1", text: "That turn took 130s", timeoutMs: 5 });
  check("a toast joins the notices", toasts, [{ kind: "mod", session: "s1", title: "band", body: "That turn took 130s" }]);
  await new Promise((done) => setTimeout(done, 30));
  check("a toast goes after its timeoutMs", removed.length, 1);
  // A holdToasts pane holds them until it closes; Escape closes a
  // closeOnEscape pane.
  onModFrame("mod.ui", { mod: "d", component: "Pane", requestId: "ask", props: { title: "Ask", holdToasts: true, closeOnEscape: true }, tree: { type: "Text", props: {}, children: ["?"] } });
  onModFrame("mod.toast", { mod: "band", session: "s1", text: "held", timeoutMs: 4000 });
  check("a toast waits behind a holdToasts pane", toasts.length, 1);
  const dialog = panes.children.find((c) => c.dataset.pane === "ask");
  sent.length = 0;
  await dialog.dispatch("keydown", { key: "Escape" });
  await settle();
  check("Escape closes a closeOnEscape pane", sent[0]?.path, "/mods/d/ui/close");
  onModFrame("mod.ui", { mod: "d", component: "Pane", requestId: "ask", tree: null, closed: true });
  check("the held toast shows once it closes", toasts.map((t) => t.body), ["That turn took 130s", "held"]);

  // A tool card a mod drew shows the drawing in its place.
  const toolCard = new El("div");
  toolCard.dataset.callId = "tu1";
  toolCard.append(new El("span"));
  transcript.append(toolCard);
  onModFrame("mod.ui", { mod: "rows", component: "ToolUse", requestId: "tu1", props: {}, tree: { type: "Text", props: { bold: true }, children: ["Bash: ls"] } });
  check("a ToolUse drawing takes the card", [toolCard.classList.contains("mods-drawn"), toolCard.children[0].className, toolCard.children[0].textContent], [true, "mods-site mods-site-ToolUse", "Bash: ls"]);

  onModFrame("mod.ui", { mod: "rows", component: "ToolUse", requestId: "tu1", tree: null, closed: true });
  check("a closed site gives the card back", [toolCard.classList.contains("mods-drawn"), toolCard.children.map((c) => c.className)], [false, [""]]);
  onModFrame("mod.ui", { mod: "rows", component: "ToolUse", requestId: "tu1", props: {}, tree: { type: "Text", props: {}, children: ["again"] } });
  onModFrame("mod.reset", {});
  check("a reset gives the card back", toolCard.classList.contains("mods-drawn"), false);

  onModFrame("mod.ui", { mod: "calls", component: "Pane", requestId: "tool-calls", tree: null, closed: true });
  check("a closed pane goes", rightcol.children[0].children.length, 0);

  // The palette lists a mod's commands; running one posts it and shows
  // its answer.
  onModFrame("mod.list", { mods: [{ name: "calls", commands: [{ name: "tool-calls", description: "Shows the calls" }] }] });
  const rows = modSlashRows();
  check("a mod's command in the palette", rows.map((r) => [r.name, r.desc]), [["tool-calls", "Shows the calls (calls)"]]);
  const said = [];
  answer = () => ({ status: 200, body: JSON.stringify({ text: "Tool calls pane opened." }) });
  sent.length = 0;
  await rows[0].run({ notice: (t) => said.push(t) }, "now");
  check("a command posts and its text shows", [sent[0].path, sent[0].body, said], ["/sessions/s1/command", { name: "tool-calls", args: "now" }, ["Tool calls pane opened."]]);
}

// A Link opens the web through the app, never a file; colours are the
// theme's; Markdown goes through the app's renderer.
{
  const link = renderTree({ type: "Link", props: { href: "https://example.test/a", label: "the docs" }, children: [] }, { mod: "m", requestId: "p" }, globalThis.document);
  check("a Link shows its label", [link.textContent, link.href], ["the docs", "https://example.test/a"]);
  const file = renderTree({ type: "Link", props: { href: "file:///etc/passwd" }, children: ["x"] }, { mod: "m", requestId: "p" }, globalThis.document);
  check("a file Link has no address", file.href ?? "", "");
  const red = renderTree({ type: "Text", props: { color: "error" }, children: ["e"] }, { mod: "m" }, globalThis.document);
  const odd = renderTree({ type: "Text", props: { color: "purple", backgroundColor: "#ff0000" }, children: ["e"] }, { mod: "m" }, globalThis.document);
  check("theme colours only", [red.style.color, odd.style.color ?? "", odd.style.backgroundColor ?? ""], ["var(--danger)", "", ""]);
}

// A reset drops every drawing, status and toast before its snapshot; a
// Markdown link opens through the app, or goes to the mod's onLinkPress.
{
  const main = new El("main");
  const composer = new El("div");
  main.append(composer);
  const rightcol = new El("aside");
  const removed = [];
  const links = [];
  installMods({
    rightcol,
    composer,
    transcript: new El("div"),
    notices: { add: (n) => n, remove: (n) => removed.push(n) },
    session: () => "s1",
    openColumn: () => {},
    openLink: (href) => links.push(href),
    document: globalThis.document,
  });
  onModFrame("mod.ui", { mod: "m", component: "Pane", requestId: "p", props: { title: "P" }, tree: { type: "Text", props: {}, children: ["x"] } });
  onModFrame("mod.status", { mod: "m", text: "on" });
  onModFrame("mod.toast", { mod: "m", session: "s1", text: "hi", timeoutMs: 60000 });
  onModFrame("mod.reset", {});
  const [, , status] = main.children;
  check("a reset clears the panes and statuses and keeps a toast", [rightcol.children[0].children.length, status.hidden, removed.some((n) => n.body === "hi")], [0, true, false]);

  const anchor = Object.assign(new El("a"), { dataset: { href: "https://example.test/x" } });
  anchor.closest = (sel) => (sel === "a[data-href]" ? anchor : null);
  const md = renderTree({ type: "Markdown", props: { source: "[x](https://example.test/x)" }, children: [] }, { mod: "m", requestId: "p" }, globalThis.document);
  await md.dispatch("click", { target: anchor });
  check("a Markdown link opens through the app", links, ["https://example.test/x"]);
  sent.length = 0;
  const pressed = renderTree({ type: "Markdown", props: { source: "x", onLinkPress: { mod: "m", handle: 6 } }, children: [] }, { mod: "m", requestId: "p" }, globalThis.document);
  await pressed.dispatch("click", { target: anchor });
  await settle();
  check("a Markdown link goes to onLinkPress", [sent[0]?.path, sent[0]?.body.value], ["/mods/m/ui/press", "https://example.test/x"]);
  const inert = renderTree({ type: "Markdown", props: { source: "x", pressableLinks: false }, children: [] }, { mod: "m", requestId: "p" }, globalThis.document);
  await inert.dispatch("click", { target: anchor });
  check("pressableLinks false leaves a link text", links.length, 1);
  let stopped = false;
  await inert.dispatch("click", { target: anchor, stopPropagation: () => (stopped = true) });
  check("a Markdown link keeps the transcript's handler out", stopped, true);
  // Enter submits only to an `onSubmit`; an input with `onInput` alone
  // posts nothing on Enter.
  const field = (props) => {
    const wrap = renderTree({ type: "Input", props, children: [] }, { mod: "m", requestId: "p" }, globalThis.document);
    const find = (n) => (n.tag === "input" ? n : n.children?.map(find).find(Boolean));
    return find(wrap);
  };
  sent.length = 0;
  await field({ onInput: { mod: "m", handle: 3 } }).dispatch("keydown", { key: "Enter" });
  await field({ onInput: { mod: "m", handle: 3 }, onSubmit: { mod: "m", handle: 4 } }).dispatch("keydown", { key: "Enter" });
  await settle();
  check("Enter submits only to an onSubmit", sent.map((s) => [s.body.element, s.body.kind]), [[4, "submit"]]);
  // No `source`: the string children are the text, as the server reads them.
  const kids = renderTree({ type: "Markdown", props: {}, children: ["[k](https://", "kid.example)"] }, { mod: "m", requestId: "p" }, globalThis.document);
  check("a Markdown with no source draws its string children", kids.textContent.endsWith("[k](https://kid.example)"), true);
}

// A drawn site never wakes the transcript's observer: one outside change,
// one draw, and a site's tree drawn again only when it changed.
{
  const observed = [];
  globalThis.MutationObserver = class extends FakeMutationObserver {
    constructor(cb) {
      super((records, o) => {
        observed.push(records.length);
        cb(records, o);
      });
    }
  };
  const transcript = new El("div");
  const composer = new El("div");
  new El("main").append(composer);
  installMods({ rightcol: new El("aside"), composer, transcript, notices: { add: (n) => n }, session: () => "s1", openColumn: () => {}, document: globalThis.document });
  const card = new El("div");
  card.dataset.callId = "loop1";
  transcript.append(card);
  await settle();
  onModFrame("mod.ui", { mod: "rows", component: "ToolUse", requestId: "loop1", props: {}, tree: { type: "Text", props: {}, children: ["drawn"] } });
  await settle();
  await settle();
  const before = observed.length;
  const site = card.children[0];
  // An outside change: one more delivery, and the drawing is the same node.
  transcript.append(new El("p"));
  for (let i = 0; i < 5; i++) await settle();
  check("an outside change draws once and settles", [observed.length - before, card.children[0] === site, card.textContent], [1, true, "drawn"]);
  // The same tree again draws nothing new inside the site.
  const inner = site.children[0];
  onModFrame("mod.ui", { mod: "rows", component: "ToolUse", requestId: "loop1", props: {}, tree: { type: "Text", props: {}, children: ["drawn"] } });
  check("an unchanged tree keeps its nodes", site.children[0] === inner, true);
  onModFrame("mod.ui", { mod: "rows", component: "ToolUse", requestId: "loop1", props: {}, tree: { type: "Text", props: {}, children: ["changed"] } });
  check("a changed tree draws again", card.textContent, "changed");
  for (let i = 0; i < 5; i++) await settle();
  // A notice card's drawing takes the card once and settles too.
  const notice = new El("div");
  notice.className = "notification-card";
  notice.textContent = "saved";
  transcript.append(notice);
  await settle();
  onModFrame("mod.ui", { mod: "rows", component: "InfoNotice", requestId: "n1", props: { text: "saved" }, tree: { type: "Text", props: {}, children: ["drawn notice"] } });
  for (let i = 0; i < 5; i++) await settle();
  const after = observed.length;
  transcript.append(new El("p"));
  for (let i = 0; i < 5; i++) await settle();
  check("a notice drawing settles", [observed.length - after, notice.textContent], [1, "drawn notice"]);
  delete globalThis.MutationObserver;
}

// A log row lands in the transcript of the session on screen; one for
// another session is a flash line.
{
  const rows = [];
  const flashes = [];
  const composer = new El("div");
  new El("main").append(composer);
  installMods({ rightcol: new El("aside"), composer, transcript: new El("div"), notices: { add: (n) => n }, session: () => "s1", openColumn: () => {}, onLog: (t) => flashes.push(t), logRow: (t) => rows.push(t), document: globalThis.document });
  onModFrame("mod.log", { mod: "guard", session: "s1", text: "saw Read", to: "transcript" });
  onModFrame("mod.log", { mod: "guard", session: "s2", text: "saw Bash", to: "transcript" });
  onModFrame("mod.log", { mod: "guard", session: "s1", text: "quiet", to: "debug" });
  onModFrame("mod.log", { mod: "timer", text: "tick", to: "transcript" });
  check("a log row is a transcript row", [rows, flashes], [["guard: saw Read"], ["guard: saw Bash", "timer: tick"]]);
}

// The transcript's link rule, which the server shares: the plain, angled
// and titled forms link; none inside a code span.
{
  const { renderInlineMarks } = await import("../ui/js/transcript.js");
  const html = renderInlineMarks('[a](https://a.example/x) [b](<https://b.example/x>) [c](https://c.example "The title") `[d](https://d.example)`');
  const hrefs = [...html.matchAll(/data-href="([^"]+)"/g)].map((m) => m[1]);
  check("every link form is a link, a code span's is not", hrefs, ["https://a.example/x", "https://b.example/x", "https://c.example"]);
  // A code span in a link's text keeps it a link; emphasis marks inside an
  // address are part of the address.
  const marked = renderInlineMarks("[`npm`](https://npmjs.example/x) [a](https://x.example/_draft_/) [c](https://x.example/`y`)");
  check("a code span in a link's text and marks in its address", [...marked.matchAll(/data-href="([^"]+)"/g)].map((m) => m[1]), ["https://npmjs.example/x", "https://x.example/_draft_/"]);
  // A fenced block's link is code, as the server reads it.
  const { parseMarkdownBlocks, renderMarkdownBlock } = await import("../ui/js/transcript.js");
  const { streamDom } = await import("./perf_fixtures.mjs");
  const blockDom = streamDom();
  const html2 = [];
  const walk = (n) => { if (typeof n?.innerHTML === "string") html2.push(n.innerHTML); for (const c of n?.children ?? []) walk(c); };
  for (const block of parseMarkdownBlocks("[e](https://e.example)\n```sh\n[f](https://fenced.example)\n```\n[g](https://g.example)")) walk(renderMarkdownBlock(block));
  blockDom.restore();
  const fenced = [...html2.join(" ").matchAll(/data-href="([^"]+)"/g)].map((m) => m[1]);
  check("a fenced block's link is no link", fenced, ["https://e.example", "https://g.example"]);
}

// A log row arriving between two parts of a streaming reply lands after
// the reply, never inside it.
{
  const { Transcript } = await import("../ui/js/transcript.js");
  const { streamDom } = await import("./perf_fixtures.mjs");
  const dom = streamDom();
  const t = dom.transcript(Transcript);
  t.apply("text.delta", { text: "part one " });
  dom.frame();
  t.pushRowAfterReply("guard: saw Read");
  t.apply("text.delta", { text: "part two" });
  dom.frame();
  const midway = t.lines.map((l) => l.kind);
  t.apply("assistant", { role: "assistant", content: [{ type: "text", text: "part one part two" }] });
  dom.frame();
  const order = t.container.children.map((c) => c.className);
  dom.restore();
  check("a row waits while a reply streams", midway.includes("notice"), false);
  check("the row lands after the whole reply, one paragraph", [order.filter((c) => c.includes("paragraph")).length, order.at(-1)], [1, "line notice"]);
}

// The row lands before the item that ended the reply (a tool call); a row
// held for one session never reaches the next.
{
  const { Transcript } = await import("../ui/js/transcript.js");
  const { streamDom } = await import("./perf_fixtures.mjs");
  const dom = streamDom();
  const t = dom.transcript(Transcript);
  t.apply("text.delta", { text: "reading it" });
  dom.frame();
  t.pushRowAfterReply("guard: saw Read");
  t.apply("tool.call", { id: "c1", name: "read_file", input: { path: "a.txt" } });
  dom.frame();
  const kinds = t.lines.map((l) => l.kind);
  const notice = kinds.indexOf("notice");
  check("a held row lands before the tool call that ended the reply", notice >= 0 && notice < kinds.length - 1 && !kinds.slice(0, notice).includes("tool"), true);
  t.apply("text.delta", { text: "mid reply in A" });
  dom.frame();
  t.pushRowAfterReply("guard: for A");
  t.resetSession("b");
  t.apply("user", { text: "hello B" });
  dom.frame();
  check("a row held for another session is dropped", t.lines.some((l) => l.kind === "notice"), false);
  dom.restore();
}

// A router retry (`reset`) drops the failed partial before the row lands;
// a mid reply item (`turn.stalled`) keeps the row held and the reply one.
{
  const { Transcript } = await import("../ui/js/transcript.js");
  const { streamDom } = await import("./perf_fixtures.mjs");
  const dom = streamDom();
  const t = dom.transcript(Transcript);
  t.apply("text.delta", { text: "failed try" });
  dom.frame();
  t.pushRowAfterReply("guard: one");
  t.apply("reset", {});
  dom.frame();
  const afterReset = JSON.stringify(dom.ser(t.container));
  check("a reset drops the partial and lands the row", [afterReset.includes("failed try"), afterReset.includes("guard: one")], [false, true]);
  t.apply("text.delta", { text: "first half " });
  dom.frame();
  t.pushRowAfterReply("guard: two");
  t.apply("turn.stalled", { seconds: 30 });
  t.apply("text.delta", { text: "second half" });
  dom.frame();
  const held = JSON.stringify(dom.ser(t.container)).includes("guard: two");
  t.apply("turn.done", { stop: { type: "end_turn" } });
  dom.frame();
  const paragraphs = t.container.children.filter((c) => c.className.includes("paragraph")).map((c) => JSON.stringify(dom.ser(c)));
  dom.restore();
  check("a stall keeps the row held and the reply one message", [held, paragraphs.some((p) => p.includes("first half") && p.includes("second half"))], [false, true]);
}

// Settings > Mods: a card per mod, its state and its actions.
{
  const pane = new El("div");
  pane.ownerDocument = globalThis.document;
  answer = (path) =>
    path === "/mods"
      ? { status: 200, body: JSON.stringify({ mods: [
          { name: "band", version: "1.0.0", scope: "dev", enabled: true, loaded: true, commands: [], tools: [] },
          { name: "guard", version: "0.1.0", scope: "project", enabled: true, loaded: false, error: "guard: did not load: the project's mods changed since they were trusted", commands: [], tools: [] },
        ] }) }
      : { status: 200, body: "{}" };
  const doc = globalThis.document;
  pane.ownerDocument = doc;
  const origCreate = doc.createElement;
  doc.createElement = (tag) => Object.assign(origCreate(tag), { ownerDocument: doc });
  await renderMods(pane);
  const cards = pane.querySelectorAll(".mods-card");
  check("a card per mod", cards.map((c) => c.dataset.mod), ["band", "guard"]);
  check("its state and error", [cards[0].querySelector(".mods-state").textContent, cards[1].textContent.includes("changed since they were trusted")], ["On", true]);
  const failed = cards[1].querySelector(".mods-state");
  check("a failed mod says so in red, its name not repeated", [failed.textContent, failed.classList.contains("is-failed"), cards[1].querySelector(".is-error").textContent], ["Failed to load", true, "the project's mods changed since they were trusted"]);
  check("its scope is a badge", cards[1].querySelector(".mods-scope").textContent, "Project");
  sent.length = 0;
  const disable = cards[0].querySelectorAll("button").find((b) => b.textContent === "Disable");
  await disable.click();
  await settle();
  check("Disable posts", sent[0], { method: "POST", path: "/mods/band/disable", body: {} });
  await settle();
  check("the pane says what it did", pane.textContent.includes("Disabled band."), true);
  doc.createElement = origCreate;
}

if (failures) {
  console.log(`${failures} failed`);
  process.exit(1);
}
console.log("all mods cases passed");

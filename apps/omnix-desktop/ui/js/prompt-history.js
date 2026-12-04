// The prompts this client sent, for the composer's `/history` popup (the terminal's
// `/history` and `tui/history.rs` adapted): kept in
// this client's own storage, never a log item, at most `CAP` entries, the
// oldest dropped first; listed by frecency, how often a text was sent
// divided by one plus the days since it was last sent (OpenCode's
// `calculateFrecency`, as the terminal reads it), ties going to the newer.
// DOM free, so `dev/diff_test.mjs` checks it in node.

const KEY = "omnix:prompt-history";
export const CAP = 1000;

function store(storage) {
  return storage ?? globalThis.localStorage;
}

// Every entry, oldest first, `{text, at}` with `at` in milliseconds; an
// unreadable store reads as empty.
export function loadHistory(storage) {
  try {
    const raw = store(storage)?.getItem(KEY);
    const list = raw ? JSON.parse(raw) : [];
    return Array.isArray(list)
      ? list.filter((e) => typeof e?.text === "string" && Number.isFinite(e?.at))
      : [];
  } catch {
    return [];
  }
}

// Records one sent prompt; a blank one is not kept. A full or refused
// store loses the entry, never the send.
export function rememberPrompt(text, at = Date.now(), storage) {
  if (typeof text !== "string" || !text.trim()) return;
  const list = loadHistory(storage);
  list.push({ text, at });
  try {
    store(storage)?.setItem(KEY, JSON.stringify(list.slice(-CAP)));
  } catch {
    // A private window or a full quota keeps no history.
  }
}

// Every distinct text, the most frecent first, with how often it was sent.
export function frecent(entries, now = Date.now()) {
  const byText = new Map();
  for (const e of entries) {
    const seen = byText.get(e.text);
    if (seen) {
      seen.uses += 1;
      seen.last = Math.max(seen.last, e.at);
    } else {
      byText.set(e.text, { text: e.text, uses: 1, last: e.at });
    }
  }
  const score = (e) => e.uses / (1 + Math.max(0, now - e.last) / 86_400_000);
  return [...byText.values()].sort((a, b) => score(b) - score(a) || b.last - a.last);
}

// A prompt's popup row: its first line cut to 60 characters, and how often
// it was sent, in the terminal's words.
export function historyRow(entry) {
  const first = entry.text.split("\n")[0].trim();
  const label = [...first].length > 60 ? `${[...first].slice(0, 60).join("")}…` : first;
  return { label, note: entry.uses === 1 ? "sent once" : `sent ${entry.uses} times` };
}

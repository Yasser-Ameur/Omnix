// Provider marks (DESIGN.md, "Provider marks"): the Claude mark beside an
// Anthropic model, a plain ring of Omnix's own beside an OpenAI one, nothing
// for a local or unknown provider (the row keeps its text alone). The Claude
// path data is inlined from `assets/brands/claude.svg` (simple-icons 16.32.0,
// CC0 1.0, 24x24 viewBox, currentColor; see that folder's README), so the
// dev `http.server` needs no copy step to serve it from `ui/`.

export const CLAUDE_PATH =
  "m4.7144 15.9555 4.7174-2.6471.079-.2307-.079-.1275h-.2307l-.7893-.0486-2.6956-.0729-2.3375-.0971-2.2646-.1214-.5707-.1215-.5343-.7042.0546-.3522.4797-.3218.686.0608 1.5179.1032 2.2767.1578 1.6514.0972 2.4468.255h.3886l.0546-.1579-.1336-.0971-.1032-.0972L6.973 9.8356l-2.55-1.6879-1.3356-.9714-.7225-.4918-.3643-.4614-.1578-1.0078.6557-.7225.8803.0607.2246.0607.8925.686 1.9064 1.4754 2.4893 1.8336.3643.3035.1457-.1032.0182-.0728-.164-.2733-1.3539-2.4467-1.445-2.4893-.6435-1.032-.17-.6194c-.0607-.255-.1032-.4674-.1032-.7285L6.287.1335 6.6997 0l.9957.1336.419.3642.6192 1.4147 1.0018 2.2282 1.5543 3.0296.4553.8985.2429.8318.091.255h.1579v-.1457l.1275-1.706.2368-2.0947.2307-2.6957.0789-.7589.3764-.9107.7468-.4918.5828.2793.4797.686-.0668.4433-.2853 1.8517-.5586 2.9021-.3643 1.9429h.2125l.2429-.2429.9835-1.3053 1.6514-2.0643.7286-.8196.85-.9046.5464-.4311h1.0321l.759 1.1293-.34 1.1657-1.0625 1.3478-.8804 1.1414-1.2628 1.7-.7893 1.36.0729.1093.1882-.0183 2.8535-.607 1.5421-.2794 1.8396-.3157.8318.3886.091.3946-.3278.8075-1.967.4857-2.3072.4614-3.4364.8136-.0425.0304.0486.0607 1.5482.1457.6618.0364h1.621l3.0175.2247.7892.522.4736.6376-.079.4857-1.2142.6193-1.6393-.3886-3.825-.9107-1.3113-.3279h-.1822v.1093l1.0929 1.0686 2.0035 1.8092 2.5075 2.3314.1275.5768-.3218.4554-.34-.0486-2.2039-1.6575-.85-.7468-1.9246-1.621h-.1275v.17l.4432.6496 2.3436 3.5214.1214 1.0807-.17.3521-.6071.2125-.6679-.1214-1.3721-1.9246L14.38 17.959l-1.1414-1.9428-.1397.079-.674 7.2552-.3156.3703-.7286.2793-.6071-.4614-.3218-.7468.3218-1.4753.3886-1.9246.3157-1.53.2853-1.9004.17-.6314-.0121-.0425-.1397.0182-1.4328 1.9672-2.1796 2.9446-1.7243 1.8456-.4128.164-.7164-.3704.0667-.6618.4008-.5889 2.386-3.0357 1.4389-1.882.929-1.0868-.0062-.1579h-.0546l-6.3385 4.1164-1.1293.1457-.4857-.4554.0608-.7467.2307-.2429 1.9064-1.3114Z";

// The OpenAI glyph: a ring, an "O" drawn as two circles of opposite
// winding so it fills as a ring in `currentColor`. It is no copy of any
// company's mark.
export const OPENAI_GLYPH = "M12 3a9 9 0 1 1 0 18a9 9 0 1 1 0-18Zm0 3a6 6 0 1 0 0 12a6 6 0 1 0 0-12Z";

// Anthropic's own company mark (assets/brands/anthropic.svg), kept apart
// from `claude.svg`: DESIGN.md 105 names it for "a provider row that names
// the company rather than a model", not for a per-model mark, so
// `providerMark` never returns it; a caller that specifically wants the
// company mark (a provider row, not a model row) can import it directly.
export const ANTHROPIC_PATH =
  "M17.3041 3.541h-3.6718l6.696 16.918H24Zm-10.6082 0L0 20.459h3.7442l1.3693-3.5527h7.0052l1.3693 3.5528h3.7442L10.5363 3.5409Zm-.3712 10.2232 2.2914-5.9456 2.2914 5.9456Z";

// `provider` is the contract's own field (`anthropic`, `openai`, `local`,
// ...); `model` is the model id/name a `route` event or a session row
// carries. A known provider decides the mark outright, including a known
// provider that is neither Anthropic nor OpenAI (`local`, a self-hosted
// deployment), so a locally served model merely named "gpt-oss" never picks
// up the OpenAI glyph by name alone. Only when the provider is unknown, null
// or undefined does the model name's own prefix decide, the same leniency
// docs/omnix.md 4.10's free-form model strings assume for a proxy or a renamed
// deployment with no provider field at all.
export function providerMark(provider, model) {
  const p = (provider ?? "").toLowerCase();
  const m = (model ?? "").toLowerCase();
  if (p) {
    if (p === "anthropic" || p === "claude_code") return CLAUDE_PATH;
    if (p === "openai" || p === "codex") return OPENAI_GLYPH;
    return null;
  }
  if (/^claude/.test(m)) return CLAUDE_PATH;
  if (/^gpt/.test(m) || /^o\d/.test(m)) return OPENAI_GLYPH;
  return null;
}

// Builds the inline `<svg>` at `size` px, or returns null when no mark
// applies (nothing for local and unknown providers, so the row keeps
// its text alone).
export function markElement(provider, model, size = 14) {
  const path = providerMark(provider, model);
  if (!path) return null;
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("width", String(size));
  svg.setAttribute("height", String(size));
  svg.setAttribute("fill", "currentColor");
  svg.setAttribute("aria-hidden", "true");
  svg.classList.add("provider-mark");
  const pathEl = document.createElementNS("http://www.w3.org/2000/svg", "path");
  pathEl.setAttribute("d", path);
  svg.appendChild(pathEl);
  return svg;
}

// Omnix's own mark (DESIGN.md "Motif and mark"): the rail, one line in,
// three out, one solid, from `assets/rail.svg` (32x32 viewBox, monochrome,
// currentColor), inlined as the Claude path above is. Each part is
// `[tag, attributes]` in the file's own order; `dev/diff_test.mjs` checks
// the copy against the file. Its homes: the title bar, the account row,
// the sessions list's empty state and the About page.
export const RAIL_PARTS = [
  ["path", { d: "M3 16H11", "stroke-width": "2.5" }],
  ["path", { d: "M11 16C14 16 14 8 17 8H20", "stroke-width": "1.25" }],
  ["circle", { cx: "21.5", cy: "8", r: "1.25", fill: "currentColor", stroke: "none" }],
  ["path", { d: "M11 16C14 16 14 24 17 24H20", "stroke-width": "1.25" }],
  ["circle", { cx: "21.5", cy: "24", r: "1.25", fill: "currentColor", stroke: "none" }],
  ["path", { d: "M11 16H29", "stroke-width": "2.5" }],
];

// The rail at `size` px. With a `label` it is an image named by it (the
// title bar's mark names the app); without one it is hidden from a screen
// reader, since the words beside it already say "Omnix".
export function railMark(size = 16, label = null) {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("viewBox", "0 0 32 32");
  svg.setAttribute("width", String(size));
  svg.setAttribute("height", String(size));
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  if (label) {
    svg.setAttribute("role", "img");
    svg.setAttribute("aria-label", label);
  } else {
    svg.setAttribute("aria-hidden", "true");
  }
  svg.classList.add("rail-mark");
  // A skipped candidate's 1.25 unit stroke is under one device pixel below
  // 32 px, so it widens to one pixel there, as `dev/make_icon.py` clamps it.
  const thin = String(Math.max(1.25, 32 / size));
  for (const [tag, attrs] of RAIL_PARTS) {
    const part = document.createElementNS(ns, tag);
    for (const [k, v] of Object.entries(attrs)) {
      part.setAttribute(k, k === "stroke-width" && v === "1.25" ? thin : v);
    }
    svg.appendChild(part);
  }
  return svg;
}

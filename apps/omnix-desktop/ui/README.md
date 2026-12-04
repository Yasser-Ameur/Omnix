# apps/omnix-desktop/ui, file map

`index.html` holds one mount point per region plus the script tags; every
region renders its own DOM into its mount point from data. `app.js` only
wires the modules together (session selection, event routing, callbacks
between regions) and owns no DOM of its own beyond that.

`style.css` is an import list: `css/tokens.css` (colour, spacing, layout
tokens), `css/base.css` (reset, type roles, the `#app`/`#shell` grid), then
one file per region. A comment under `ui/` that cites "spec section N"
means region N of the table below.

| Region (section) | Mount point | JS module | CSS file |
|---|---|---|---|
| Title bar (1) | `#titlebar` | `js/titlebar.js` | `css/titlebar.css` |
| Sidebar (2) | `#sidebar` (its tab strip, Sessions and each plugin's `tab`, at the top) | `js/sidebar.js` | `css/sidebar.css` (phone: `css/mobile.css`) |
| Thread header (3) | `#header` | `js/header.js` | `css/header.css` |
| Transcript (4) | `#transcript`, `#approval-card` | `js/transcript.js`, `js/approval.js` | `css/transcript.css` |
| Composer (5) | `#composer` | `js/composer.js` | `css/composer.css` (also `#status-line`) |
| Right column (6) | `#rightcol` (diff pane `#diff-pane` inside it) | `js/rightcol.js` (diff pane: `js/diff-pane.js`) | `css/rightcol.css` |
| Settings (7) | `#settings-page` | `js/settings.js` | `css/settings.css` |
| Popovers (8) | `#popovers` | `js/popovers.js` | `css/popovers.css` |

Shared, not tied to one region:

- `js/api.js`: the one place that calls `fetch` (dev mode) or
  `window.__TAURI__.core.invoke` (the app). Every module reaches the server
  through it.
- `js/marks.js`: the provider marks (DESIGN.md "Provider marks"): the
  Claude mark from `assets/brands/`, inlined so no copy step is needed to
  serve it from `ui/`, and Omnix's own ring for OpenAI's models. Used by `composer.js`, `rightcol.js`, `settings.js` and
  `status.js`. It also holds `railMark`, Omnix's own mark (`assets/rail.svg`
  inlined, DESIGN.md "Motif and mark"), drawn by `titlebar.js` (the title
  bar's left corner), `sidebar.js` (the account row's avatar and the empty
  sessions list) and `settings-panes.js` (the top of About). The route
  shows once, in the composer's model chip.
- `js/plugins.js`, `js/plugin-slots.js`, `js/plugin-frame.js`: the
  plugin host: which plugins are live, the node
  each slot draws (a sidebar section, a sidebar tab, a pane, actions, the
  chat slots) and the runtime inside every sandboxed plugin frame;
  `css/plugins.css` styles them. `sidebar.js` mounts the `sidebar` and
  `tab` slots and draws the tab strip from the `tab` mount.
- `js/status.js`: the bottom status line (`#status-line`), state glyph,
  model and cost.
- `js/overlay.js`, `overlay.html`, `overlay.test.html`: the mascot overlay,
  a separate Tauri window (`main.rs`'s `mascot-overlay`), not part of this
  file map.

Dev harness: `dev/fake_server.py` (a canned `omnix serve` with a second
project cwd, a session already `running` with no stream opened, and a
`/launch-config` route for the Servers panel), `dev/shoot.py` (screenshot
capture into `dev/screenshots/`). The routes and event shapes these modules read are listed in
`docs/omnix.md` section 4.10.

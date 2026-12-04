# Omnix design

Omnix's surfaces are the terminal client, the desktop client and the mascot (`docs/omnix.md` 4.11 to 4.14).

Omnix is for a maker in a long session and an operator glancing at it at 02:00: it runs each request through the candidates the user ordered and logs every turn. Its pair is plain and exact. The terminal's chrome is ink on paper with no chromatic accent, and the desktop's adds two blues; the four run states carry the hues the terminal has, and the mascot carries the one colour the user chooses. The distinctive move is the rail: one request enters on the left, the candidates fan out as thin lines, and the one that answered is the only line drawn solid.

## Not this
- A terracotta or amber accent on cream: amber is the waiting state's and the mascot's, never the chrome's.
- A cyan or blue accent in the terminal: there the states are the only hue and the chrome keeps ink. The desktop has two blues. `--accent` fills an open pane's header button, a switch that is on, a selected tab's mark, a primary button and the notification card, and colours the active sidebar icon; `--info` colours a link, a code keyword, the unread dot, the usage bar and the context ring.
- A glowing orb, a sparkle or a node graph as the mark: the mark is the rail, drawn from the router.

## Colour
```css
:root {
  --ground: #101112;   --surface: #17181A;   --surface-2: #1E2023;
  --ink: #E7E3DA;      --ink-2: #A9A59C;     --ink-3: #8E8A82;
  --line: #2A2C30;     --line-strong: #6A6E76;
  --accent: #E7E3DA;   --accent-ink: #101112; --accent-rgb: 231,227,218;
  --wait: #E0A63A;     --wait-ink: #1C1300;
  --ok: #6FBF73;       --danger: #E5645A;     --run: #E7E3DA;
  --pet: #E0A63A;      /* the user's choice; defaults to the waiting amber */
  --focus-ring: 0 0 0 2px var(--ground), 0 0 0 4px var(--ink);
}
@media (prefers-color-scheme: light) {
  :root {
    --ground: #F4F1EA;   --surface: #FFFFFF;   --surface-2: #ECE8DF;
    --ink: #111111;      --ink-2: #4A4741;     --ink-3: #6B675F;
    --line: #D9D4C9;     --line-strong: #8A857B;
    --accent: #111111;   --accent-ink: #F4F1EA; --accent-rgb: 17,17,17;
    --wait: #8A5A00;     --wait-ink: #FFFFFF;
    --ok: #2E7D32;       --danger: #B3261E;     --run: #111111;
    --focus-ring: 0 0 0 2px var(--ground), 0 0 0 4px var(--ink);
  }
}
```
These are the base tokens and the terminal's mapping, where `--accent` is the ink. The desktop keeps its own values under the same names in `apps/omnix-desktop/ui/css/tokens.css`, with a neutral grey ramp (below). There `--accent` is a blue (#2a72c0 dark, #2a63b8 light) under white `--accent-ink` (4.92:1 dark, 5.87:1 light): a primary button is a filled `--accent` button, and the selected sidebar row fills with `--surface-2`, never a colour. `--wait` is the one state allowed to fill (the approval card); the others are text and glyphs.

| Pair | Ratio | Floor |
|---|---|---|
| --ink on --ground, dark | 14.76 | 4.5 |
| --ink-3 on --ground, dark | 5.50 | 4.5 |
| --ink-2 on --ground, dark | 7.70 | 4.5 |
| --wait on --ground, dark | 8.72 | 4.5 |
| --ok on --ground, dark | 8.44 | 4.5 |
| --danger on --ground, dark | 5.67 | 4.5 |
| --wait-ink on --wait, dark | 8.48 | 4.5 |
| --line-strong on --ground, dark | 3.69 | 3 |
| --ink on --ground, light | 16.74 | 4.5 |
| --ink-2 on --ground, light | 8.21 | 4.5 |
| --ink-3 on --ground, light | 4.99 | 4.5 |
| --wait on --ground, light | 5.25 | 4.5 |
| --ok on --ground, light | 4.55 | 4.5 |
| --danger on --ground, light | 5.79 | 4.5 |
| --wait-ink on --wait, light | 5.93 | 4.5 |
| white on --danger and on --ok, light | 6.54 and 5.13 | 4.5 |
| --line-strong on --ground, light | 3.25 | 3 |
| desktop --diff-count-add / --diff-count-del on --ground, dark | 7.38 / 6.33 | 4.5 |
| desktop --diff-count-add / --diff-count-del on --field, dark | 5.56 / 4.77 | 4.5 |
| desktop --diff-count-add / --diff-count-del on --ground, light | 5.07 / 6.08 | 4.5 |
| desktop --ink-summary on --ground, dark | 5.41 | 4.5 |
| desktop --ink-2, --diff-count-add, --diff-count-del on --surface-hover, dark | 5.38, 6.11, 5.24 | 4.5 |
| desktop --ink-2, --diff-count-add, --diff-count-del on --surface-hover, light | 5.19, 4.65, 5.58 | 4.5 |
| desktop --diff-count-add / --diff-count-del on --diff-add-bg / --diff-del-bg, dark | 5.25 / 4.87 | 4.5 |
| desktop --diff-count-add / --diff-count-del on --diff-add-bg / --diff-del-bg, light | 4.58 / 5.40 | 4.5 |

`--line` is a hairline for separation only, never a control edge; control edges use `--line-strong`.

## Type
IBM Plex Sans and IBM Plex Mono, from fontsource (`@fontsource/ibm-plex-sans`, `@fontsource/ibm-plex-mono`); the terminal client uses whatever mono the terminal has.

| Role | Face | Size | Weight | Tracking |
|---|---|---|---|---|
| Title (session name, dialog title) | Plex Sans | 20 px / 1.25; the desktop thread header sets its title at 13 px on one line | 600 | 0 |
| Body and transcript prose | Plex Sans | 15 px / 1.6, one size up from the 13 px chrome | 400 | 0 |
| Small (status line, meta) | Plex Sans | 13 px / 1.4 | 400 | 0.01em |
| Code, tool calls, paths, numbers | Plex Mono | 13 px / 1.5 | 400 | 0 |
| Cost and token counts | Plex Mono, tabular | 13 px | 500 | 0 |

The mono carries every value a person compares: cost, tokens, the model id, paths and diffs. Prose never carries a number in bold.

## Shape and space
| Element | Radius |
|---|---|
| Buttons, inputs, cards | 6 px |
| Nested inside a card with an 8 px gap | 0 (6 minus 8 clamps to square) |
| The approval card | 6 px, a 1 px `--line-strong` edge, a `--wait` left bar 3 px wide |
| Mascot overlay | 12 px, the one floating thing |
| User turn bubble (desktop) | 16 px, on `--surface`, right aligned |

Spacing steps 4, 8, 12, 16, 24, 32, 48. Shadow only on the things that float: the mascot overlay and a menu take `0 8px 24px rgba(0,0,0,.35)` dark and `.12` light, and a dialog takes `--shadow-dialog` (Rename and delete). Hairlines are 1 px `--line`. Layout tokens: `--container-max: 880px` (the transcript column), `--gutter: 16px`, `--section-y: 24px`, `--focus-ring` above.

## Motif and mark
The rail. From the router: a request enters from the left as one line, splits into as many thin lines as the route has candidates, and the candidate that answered continues to the right as the only solid line. The mark is the smallest rail: one line in, three out, one solid; at 16 px it reads as a three pronged fork with one tine bold. `assets/rail.svg`, monochrome, `currentColor`. In the desktop it appears as the favicon and tray icon, in the title bar's left corner, in the account row's avatar, at the head of Settings > About and in the empty sessions list (`apps/omnix-desktop/ui/js/marks.js`). It never appears as decoration behind text, in a hero, or animated for its own sake.

## Motion
Curve `cubic-bezier(.2,.7,.2,1)`. State changes only: a state glyph changes in 120 ms, a card enters in 160 ms with a 4 px rise. Streaming text appends with no animation. Under `prefers-reduced-motion` every duration is 0. The mascot's motion follows its own state table (`docs/omnix.md` 4.14) at 8 frames a second and freezes on its idle frame under reduced motion.

## Voice
1. Say which model spoke and what it cost, in the status line, every time.
2. A state is a fact, not a mood: waiting on you, running a tool, done, failed.
3. Never exclaim, never apologise, never narrate the mascot.
On voice: "Sonnet 5 answered, 0.004 USD, two candidates skipped for cooldown."
Off voice: "Working some magic for you! 🎉"

## The terminal and desktop clients follow familiar conventions

Omnix follows the keybindings and transcript layout that users of Claude Code and Codex already know, so a person moving between them finds things in the same places. Some desktop values were sampled from screenshots of those apps: a tool card's hairline and output ink, the diff count green, the send disc's greys and the dark accent (#2a72c0, the Claude desktop app's toggle fill) from the Claude desktop app, and the white light composer field from Codex. The rail mark, the mascot, the type, the voice and the names are Omnix's own, and no other vendor's logo or wordmark appears in Omnix's own mark, header or footer.

The terminal client uses the structure of a ratatui history view (history cells, composer, footer, approval modal, slash popup) and a transcript grammar of `⏺` tool lines with `⎿` results, working verbs with elapsed time and tokens, and `? for shortcuts`. Every role it colours (dim, accent, success, error, warning) maps onto ink, ink-3, wait, ok and danger.

The desktop client has a sessions sidebar, the transcript, an approval card, a diff pane, notifications and a tray. Its register is neutral: a cool white ground and a near black ground, neutral greys for surfaces, text and hairlines, and the states as the only hue besides the two blues, `--accent` and `--info`. The values live in `apps/omnix-desktop/ui/css/tokens.css` under the same token names as the terminal's, plus the tokens below that only the desktop needs, such as `--field`, the composer's own ground (white in light, surface 2 in dark). A neutral grey ramp is no vendor's brand colour.

### Window layout

The window has a title bar, a sidebar, a thread header, the transcript, the composer with a bar above it, and a right column of panels. Two desktop tokens frame it: `--chrome`, the sidebar and title bar's background (#111111 dark, #f3f3f3 light, one step darker than `--ground` in dark), and `--panel-line`, the right column's panel border (#2d2d2d dark, #dcdcdc light). Dark `--surface-2` is #303030, which keeps `--ink-2` on it above 4.5:1; every text pair is measured in `tokens.css`'s header comment.

The thread header carries the title and its menu and no model, cost or route: the model is shown once, in the composer's chip. The header's terminal, diff and browser buttons fill with `--accent` and `--accent-ink` while their pane is open. The right column holds four separate bordered panels with a gap between them, in this order: Background tasks, Browser, Terminal, Diff; each has expand and close controls. The column collapses once the main area is narrower than 560 px. Below 640 px the sidebar becomes a fixed overlay with the menu shadow. A sidebar row is 26 px tall; a spawned child session is not listed there, since it shows as a Background tasks card. The account row shows the rail mark and "Omnix".

### Composer

The composer's bottom row shows the model chip and the effort chip as two pills, and a context usage ring beside them, filled to the session's input tokens over its model's context window and hidden whenever that share is unknown. The ring's arc is `--info` on a `--line-strong-2` track, both measured against `--field`. The bar above the composer shows the project and branch on its left and, on its right, the diff totals and a Create PR split button: its main half fills the composer with a prompt asking the agent to open the pull request, and its caret offers that same fill or copying the branch name. No UI code pushes or calls GitHub itself. A slash at the start of an empty field opens a popover of the composer's commands.

The send and stop control is one 28 px neutral grey disc at the field's end, `--send-fill` (#919191 dark, #878787 light), carrying an up arrow while idle and a filled square while a turn runs or waits on an approval; the glyph is #262626 in dark (4.85:1) and `--ink` in light (5.4:1). Stop has no `--danger` outline: the user stopped it and nothing failed.

While a turn runs the placeholder reads `Enter to steer, Tab to queue`. Queued chips above the field are `--surface-2` pills with a `--line-strong-2` edge, since dark `--surface-2` is only about 1.06:1 on `--field`. A steer not yet logged is a user card with a Steering caption in `--ink-2` and a dashed `--line-strong` outline. The field grows with its text up to 160 px. The composer draws its focus as its own border in `--ink-2`.

### Exec cards

A command card's outcome sits at the header's right edge: `Failed (exit N)` in sans 12 px, weight 600, `--danger` (6.24:1 on the dark `--ground`, 5.26:1 on light), then the duration in sans 12 px `--ink-2` with tabular figures; a success shows the duration alone, a search's exit 1 reads `exit 1` and a denied call `Denied`, both in the same muted sans. Words the harness writes where output would be (`No output`, or why a call was closed) are a muted sans 12 px `--ink-2` note outside the output box; a call whose process never finished reads `Interrupted` the same way.

The card is `--ground` in a `--line-card` hairline (#2d2d2d dark, #e3e3e3 light). The header's name is regular weight `--ink-soft` at 15 px. The command box sits on `--surface-inset` (#1a1a19 dark, #f9f9f9 light) in the same hairline, with no rule between the box and the output. In the command the first word of every pipeline stage is `--info`, a quoted span `--ok` with a variable inside it `--wait`, a leading assignment's name in ink and its value `--ok`; flags keep the command's ink. The `$ ` prompt takes `--ink`. The approval card's command box uses the same highlighter (`--info` 7.41 / 5.39, `--ok` 6.56 / 5.07, `--wait` 7.12 / 5.93 on `--field`).

Output previews five head and five tail rows, wrapped at the output box's measured width, at 13 px on a 1.6 line height, around an `--ink-2` sans `… +N lines` button with tabular figures; once expanded the server's own cut reads as a muted `… M lines not kept`, and `Show less` folds it back. Output is drawn in `--ink-soft` (#c3c2b7 dark, #3b3b38 light; 10.19 / 11.24 on `--ground`), one step under the prose ink. On `--ground` the output pairs measure `--ink` 15.88 / 19.44, `--ink-soft` 10.19 / 11.24, `--ink-2` 6.49 / 5.66, `--danger` 6.24 / 5.26.

ANSI colour maps to measured tokens only, on `--ground`: red `--danger`, green `--ok` (8.70 / 5.07), yellow `--wait` (9.45 / 5.93), blue and cyan `--info` (9.83 / 5.39), bold as weight 600, anything else the output's own ink. The terminal pane's `--term-*` palette is not used here: two of its dark values fall under 4.5:1 (`--term-0` and `--term-8`), and its red and green differ from `--danger` and `--ok`.

A decision line is a sans sentence (`✔ Allowed running cargo test for this session`, `✘ Denied the edit to src/lib.rs: "use a temp dir"`, `✘ Cancelled reading .env`) at 15 px in `--ink-summary`, its glyph alone in `--ok` or `--danger` (8.46 / 5.07 and 6.06 / 5.26 on the ground), with only its command in mono, in a chip at 13 px on `--surface-inset` in the `--line-card` hairline, where `--ink-summary` holds 5.16 / 4.84. It sits in time order: an allow above the call it allowed; a denial or a cancel, whose call never ran, after that call. The approval card's options are one list in `--ink`, the focused row marked `›` on a `--surface-2` fill, its footer `Enter to confirm, Esc to deny` in 12 px `--ink-2` with the keys in 600, and a parked call's `waiting on you` in `--wait`. A streak's summary line is 15 px `--ink-2`, only its `N failed` fragment in `--danger`, and keeps a command it names in sans; its chevron turns in a 1 em square about its own centre.

### Read runs and diff titles

A merged run of reads is a card like a tool card: `--ground` in a `--line-card` hairline, its header `Read N files` in regular 15 px `--ink-soft` after the file glyph in `--ink-2`, the files' names after it at 15 px in `--ink-2` (6.49 / 5.10), cut with an ellipsis, and a chevron at the right edge that turns 90 degrees open. Opened, its cards sit as flat, borderless rows inside the run's one frame, 4 px above and below each row, every row after the first under a `--line` hairline with 8 px above its header. A run that is its streak's only row drops its own frame and header. A successful read, search or listing's count (`Read 42 lines`) is a control: sans 12 px `--ink-2` with tabular figures and a turning chevron, hover `--ink`.

The files changed card and the approval card title each file in sans: `Added`, `Deleted` or `Edited <file>`. The card is `--ground` in the `--line-card` hairline with a 4 px vertical pad, a diff glyph in `--ink-2`, then the title at 15 px regular `--ink`; its rows are sans 15 px with the path in `--ink`, header and rows on one 26 px pitch, every glyph and file icon in one 16 px box so names start in one column, and every count in regular weight with tabular figures. A long path ends in an ellipsis before the counts. A row's hover is `--surface-hover` (#262626 dark, #f5f5f5 light). Every chevron is one `›` in a 16 px box in `--ink-2`, turned down while its rows or diff show; a row with nothing to open keeps the empty box, so its counts end in the same column as its siblings'. A deleted file reads `+0 -N` with a muted `deleted` after it on a row of several. A row whose counts are unknown shows its kind word alone, never a partial `+N -N`.

The approval card draws the transcript's own inline diff: 12 px mono, one line number gutter in `--ink-2` (4.62 and 4.99 on the add and remove tints dark, 5.11 and 5.02 light), the `--diff-add-bg` and `--diff-del-bg` tints under `--diff-count-add` and `--diff-count-del`, so a removed line and its `-N` are one red. `--danger` stays the ink of a failure, which is not a removal. The Review pane draws the same diff with an old and a new line number gutter side by side; the inline diff keeps one gutter to fit the transcript's column. Four desktop tokens serve these cards, each measured in the table above: `--surface-hover`, `--diff-count-add`, `--diff-count-del`, and `--ink-summary`, which the light theme reads as `--ink-2`.

## Provider marks
The desktop shows the Claude mark beside Anthropic's models and a plain ring of Omnix's own beside OpenAI's, in the model picker, the status line and the routes page. The Claude mark comes from `assets/brands/` (see its README for its source and licence). Both render in `currentColor` at 14 px in a 13 px line and 16 px in a row, and never appear in Omnix's own mark, header or footer. A mark identifies another company's model; it borrows no brand colour.

## Fork

Fork from here is a 22 px square button 8 px (`--space-2`) left of a user card, with a hover bridge over the gap, centred on the card's last line, holding a 16 px branch glyph at 1.5 stroke in `--ink-2`. It is transparent and unclickable (`opacity: 0` with pointer events off, never `visibility`, so Tab still reaches it) until the card is hovered or holds keyboard focus; its hover ground is `--surface-2` with `--ink`. Its tooltip reads `Fork before this message and edit it in a new session` and its accessible name `Fork from here`. Fork also sits under Rename in the title menu and a row's menu, disabled while the row runs a turn with `Wait for the turn to finish` under it in 12 px `--ink-2` (5.52:1 dark, 4.60:1 light on `--surface`).

The fork's marker is the shared notice line `Forked from <title>`, 12 px (`--space-3`) under the card or reply before it, its title a link in `--ink`, underlined; once the source is deleted the title is plain text. A refused fork's flash reads `--danger` on `--surface` (5.30:1 dark, 4.74:1 light) and stays 5 s. An edit card whose outcome the fork could not know reads `Outcome unknown` in its header in sans `--ink-2` and keeps its diff drawn as applied. An edit card whose call failed or never ran reads `Not run` or `Failed` in its header, greys its totals to `--ink-2`, names its target after the tool (`Edit src/lib.rs`, `Edit 2 files`), and folds its diff behind a sans `Show the attempted change` toggle whose opened diff keeps its signs in `--ink-2` with no line tint, so an attempted change does not look applied. A call the fork closed keeps the neutral card border, gives its reason only in the header's tooltip, and its streak counts it apart from failures. A call a Stop cut off reads `Interrupted` the same way.

A user card's file chip is `--ink` on `--surface-2` (11.5:1 dark, 15.9:1 light). On an image tile in the composer the size reads `--media-scrim-ink` on `--media-scrim` (9.29:1 over white, 21:1 over black), one pair for both themes since it lies over an image; on a file tile it reads `--ink` on `--surface` (13.87:1 dark, 18.88:1 light).

## Rename and delete

The delete dialog is a 400 px `--surface` card on a `--scrim`, `--radius-overlay`, a `--panel-line` border and `--shadow-dialog`, a 15 px semibold title, the body in `--ink-2` with the session's name in `--ink`, Cancel as a `--surface-2` button and Delete filled `--danger-fill` with `--danger-fill-ink` (white, 5.26:1; its hover `--danger-fill-hover` 6.66:1), one red for both themes. When the delete will stop a turn the button reads `Stop and delete`, and the wording follows the row while the dialog is open. The row menu's Delete reads `--danger`, and its highlight is `--danger-tint` because light `--danger` on `--surface-2` measures 4.29:1; on the tint it is 4.67:1 light and 4.80:1 dark.

A rename box keeps the title's place and size: `--field` with a 2 px `--accent-edge` focus mark. Dark takes a lighter blue step, #4a8ad6, because `--accent` measured 2.80:1 on `--field`, under the 3:1 a focus indicator needs; the step gives 3.87:1, and light keeps `--accent` (5.87:1). F2 on a focused row renames it. A refused rename keeps the box open with the server's reason in a small `--surface` card under it in `--danger` text; a blank title reads `A title cannot be empty.` there.

A sidebar row's `...` button (a 24 px hit area, out of the tab order; Shift+F10 or the menu key opens the same menu) appears on hover, on keyboard focus and while its menu is open. The row keeps its hover ground while its menu or the delete dialog acts on it. That ground is `--row-hover` (#222222 dark, #eeeeee light), between `--chrome` and `--surface-2`, so only the selected row reads as filled (`--ink-2` on it 5.65:1 dark, 4.88:1 light). The button's own hover square is `--surface-3` (`--ink` on it 9.59:1 dark, 13.77:1 light). A focused row and the title chevron draw their focus ring inside themselves, a 2 px `--ink` inset. `--scrim` and `--shadow-dialog` are 0.6 and 0.5 black in dark, 0.32 and 0.18 in light.

## Surfaces
- `apps/omnix` terminal client maps `--ink`, `--ink-3`, `--wait`, `--ok`, `--danger` onto the terminal's default, bright black, yellow, green and red, and never sets a background.
- `apps/omnix-desktop/ui/css/tokens.css` holds the desktop's values for both themes.
- `assets/rail.svg` reads `currentColor`. The mascot overlay paints the sprite in the skin's palette from `pet.toml`, which defaults to `--pet`'s amber, paints the error row in `--danger`, and reads nothing else from here.
- `assets/readme/` holds the README's screenshots, captured from the desktop app; `assets/readme/README.md` says how each is made.

## Terminal pane colours

The desktop terminal pane has its own 16 ANSI colours, `--term-0` through `--term-15` in `tokens.css` (black through white, then the bright set), read by `apps/omnix-desktop/ui/js/terminal.js` and by no other surface. Each theme has its own values, since a colour tuned for a near black ground measures well under 4.5:1 on white. Every value clears 4.5:1 against its own theme's `--ground` but two dark ones, measured on the dark `--ground` (#151515): `--term-0` (black on a near black ground, 1.27:1, kept black since a shell picks it as black) and `--term-8` (bright black, the grey a shell uses for muted text such as `ls` timestamps, 3.43:1, held to the 3:1 floor this file grants a control edge, since a shell picks it to read as muted). The pane draws an unstyled cell in the app's own `--ground` and `--ink` and its tab strip in `--surface` and `--surface-2`, so a shell's own colours are the only chroma inside the pane. The 16 colour ANSI convention belongs to no vendor.

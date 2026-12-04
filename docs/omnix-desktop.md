# The desktop app

`apps/omnix-desktop` is a Tauri 2 client of `omnix serve` (`docs/omnix.md` 4.12). It is its own Cargo workspace. The front end (`ui/`) is plain HTML, CSS and ES module JavaScript with no bundler; the Rust side (`src/`) owns the window, the tray, notifications, the server process, the browser pane and the native dialogs. Its visual rules are in `DESIGN.md`.

On start the app reads `~/.omnix/serve.json` and reuses that server when it answers `GET /health` and accepts the token; otherwise it starts the `omnix` binary (`OMNIX_BIN`, else the `omnix` beside the app's own executable) with `--port 0` and waits up to five seconds for it, off the main thread, so the window shows before the server is ready (`src/client.rs`, `ensure_server`). Each session's events reach the page through the `events` command, which follows `GET /sessions/{id}/events` from a given `seq`, reconnects with backoff on a drop and never forwards an item twice (`src/events.rs`); `events_all` follows the server wide `GET /events` the same way, so the sidebar and the Background tasks panel stay live.

## Build from source

`v0.2.0` tags the source. Binaries are built by `.github/workflows/omnix-release.yml` only when a tag shaped `omnix-v*` is pushed, and none has been, so there are no binaries to download. The app builds from a checkout. Linux needs Tauri's system prerequisites (WebKitGTK and its kin) and macOS needs Xcode's command line tools.

1. Build the `omnix` binary from the repository root: `cargo build -p omnix-app --locked`.
2. Place it where the Tauri build looks for its sidecar (`bundle.externalBin` in `apps/omnix-desktop/tauri.conf.json`), named for the target triple, for example `apps/omnix-desktop/binaries/omnix-x86_64-pc-windows-msvc.exe` on Windows. CI does exactly this before it builds the app (`.github/workflows/ci.yml`, the `desktop` job).
3. Build or run the app with `--manifest-path apps/omnix-desktop/Cargo.toml`. With `OMNIX_BIN` set, the app starts that binary instead of the one beside it.

The app's own gates are `cargo fmt`, `cargo clippy` and `cargo test` with that manifest path, run on Windows in CI, and the page tests under `dev/` (`CONTRIBUTING.md` lists them).

**Planned:** installers and updates. `tauri.conf.json` names NSIS, MSI, DMG, `.app`, AppImage and `.deb` targets, and `.github/workflows/omnix-release.yml` builds them. It also measures the Windows installer and the app with its `omnix` sidecar against 20 MB, and only warns when either is over, so that check does not hold a release back: no installer has been built and measured yet. The app carries Tauri's updater plugin with no feed and no public key: Settings > About's Check for updates refuses while `src/desk.rs`'s `UPDATER_PUBKEY` is empty or `~/.omnix/desktop.json` names no `updater.endpoint`. A signed update feed needs a Tauri signing key, signed bundles with a `latest.json` from the release workflow, and a public place to serve them; none exists yet.

## Dev loop

`dev/fake_server.py` plays the server's routes and event shapes with canned data (a route, a streamed answer, a tool call, a parked patch). Serve `ui/` with `python -m http.server` and open `index.html?port=<fake>&token=devtoken` to exercise the page in a browser with no built binary and no provider key; in this dev mode the page calls the server directly instead of through Tauri commands. The `dev/test_*.py` files drive the real `ui/` through Playwright in headless Chromium against the fake server, and a few against a real `omnix serve` when `OMNIX_BIN` names a binary (they skip without one, saying so). `dev/diff_test.mjs`, `dev/plugins_test.mjs` and `dev/plugin_slots_test.mjs` run on plain Node. `dev/shoot.py` and the other `dev/shoot_*.py` scripts capture screenshots into `dev/screenshots/`. `dev/make_icon.py` renders the window, taskbar and tray icons from `assets/rail.svg`.

## The window

- **Sidebar.** Sessions grouped by project, newest first; a search box over `GET /search`; Pin, Archive, Usage, Rename, Fork, Copy session ID and Delete in each row's menu and in the header title's menu; an `Archived (N)` section folded at the foot; an `--info` dot on a row whose last turn end or approval nobody has read. The open session is marked read once its transcript's foot shows in a visible window (`POST /sessions/{id}/read`).
- **Transcript.** Streaming replies, tool cards, decision lines, the files changed card with Undo and Redo (`ui/js/undo.js`), and the notices the server logs. A session opens through the paged log and then follows its stream from the last `seq` read; the page holds the last 50 messages with a "Load earlier messages" button.
- **Composer.** The model and effort chips (the picker lists the route's candidates, then every catalog model of the route's providers, with each one's context window and price), the permission mode chip, a context usage ring, attachments, and slash commands, which cover every command the terminal client has. While a turn runs, Enter steers it and Tab queues the message.
- **Right column.** Four panels: Background tasks (one card per child agent, long command or running top level session), Browser, Terminal and Diff. The column collapses when the main area would be left under 560 px beside it (`ui/js/main-narrow.js`).
- **Notices.** A toast's session is also kept as a card under the session header with "Jump to it" (`ui/js/notices.js`); at most five stay, a pending decision the last to go.

### Background tasks

The panel (`ui/js/rightcol.js`) draws one card per row whose `kind` is `agent` or `command`, plus any running top level session: a kind label, the title, a live elapsed time, the model with its provider mark, tokens, tool uses, the current activity and a View transcript link. Cards split into In progress and a folded Done list. A delegated `Agent` call on the `claude_code` route opens a group in the transcript that holds the rows that follow until its result, folded under "Agent: <description>", and is mirrored as a card.

### The browser pane

A tab strip, back, forward, reload and a URL field restricted to `http`, `https` and localhost (`src/browser.rs`, `allowed_origin`). Each tab is a Tauri child webview over the pane's rectangle; in dev mode the same strip drives an `<iframe>`. The Servers list under it reads `.claude/launch.json`: Start runs an entry's command with no console window, its output in `<home>/logs/launch-<name>-<hash>.log`, waits up to 30 s for its port and opens a tab there; Stop and quit kill the whole process tree; Open log opens the file.

### The terminal pane

A real pty per tab from the server (`apps/omnix/src/terminal.rs`), drawn by `ui/js/terminal.js`, a VT parser written for this client (SGR colour, cursor moves, the alternate screen, bracketed paste, 5000 lines of scrollback). Its 16 colours are the `--term-*` tokens (`DESIGN.md`, Terminal pane colours).

### Keys

One handler in `ui/js/app.js`, Cmd in place of Ctrl on macOS. A focused terminal keeps every key.

| Key | Does | Menu row |
|---|---|---|
| Ctrl+N | a new session in the folder of the session on screen (the folder picker with none) | File > New session |
| Ctrl+W | back to the empty state; the session and its draft stay | File > Close session |
| Ctrl+Shift+W | closes the right column | View > Close right column |
| Ctrl+, | opens Settings | View > Settings |
| Ctrl+1 to Ctrl+9 | chooses a sidebar tab | |
| Ctrl+F | the sidebar's search, while the sidebar has focus | |

The global push to talk key (`Ctrl+Shift+Space` until Settings > Keyboard shortcuts changes it) focuses the window and the input; the desktop records nothing on that key itself.

## Settings

Settings (`ui/js/settings.js`, its sections in `ui/js/settings-panes.js`) holds no control that does nothing:

- **General**: the active session, its folder and its default mode; close to tray and start at login (both off by default; start at login is Windows only).
- **Appearance**: theme and animation.
- **Notifications**: four switches, a session waiting for a decision, a turn ending, a child agent finishing and a plugin's routine running, saved in `~/.omnix/desktop.json`, all on by default and shown only while the window is unfocused (`src/notify.rs`).
- **Voice**: the dictation engine and its state from `GET /doctor`, the engine and URL through `POST /setup/dictation`, the whisper download, and a three second test that records on the server machine's microphone.
- **Keyboard shortcuts**: the push to talk key, set by pressing it, and the app's own keys.
- **Providers**: one card per provider from `GET /doctor`. Anthropic, OpenAI, DeepSeek and the local server take a key in a password field sent in the body of `POST /setup/key`, which stores it in the OS credential store; no URL, answer or log line carries it. The Claude Code and Codex cards have Sign in and Sign out (`docs/omnix.md` 4.10, Sign in): the card shows the CLI's URL as a link, a device code with Copy, a field for a code the browser shows, and Cancel. The Claude Code card also takes a `claude setup-token` token.
- **Permissions**: the session's mode, its sandbox mode and enforcement with the switch, the resolved settings file by file (`GET /settings`), and the trust store with Revoke.
- **Hooks**: `disableAllHooks` and `allowManagedHooksOnly` as the settings set them, a switch trusting the folder's project hooks, and each file's hooks with whether they run.
- **MCP servers**: the servers the open session's folder reaches (`GET /mcp`), each with its scope, transport, state and reason; Approve for a project server waiting for approval, Reconnect for one that can start (`ui/js/settings-mcp.js`).
- **Mods**: a card per mod with its scope, state, commands and tools, and Enable, Disable and Reload (`ui/js/settings-mods.js`).
- **Remote**: below.
- **Usage**: every session's model, tokens and cost, dearest first.
- **About**: the version and commit from `GET /health`, Check for updates, and this file rendered from `GET /docs`.

Every settings route reaches the server through one app command, `settings_request`, which refuses any route not on its allow list (`src/desk.rs`, `ROUTES`). That command and the others that act (`set_desktop_settings`, `terminal_input`, `quit`) take a per run key handed once to `ui/js/api.js` as it loads, and quit acts only on a fresh single use nonce from a trusted click.

## App lifecycle

`src/lifecycle.rs` holds what follows unless another file is named.

- **One app per home.** `<home>/desktop.lock` is held under an exclusive OS file lock for the app's life. A second launch hands its folder or `omnix://` link to the first through a loopback port and a per run token written to `<home>/desktop.handoff.json`, then exits; the first shows its window and asks before opening anything. The lock is per home, so an app with a scratch `OMNIX_HOME` runs beside the user's.
- **Quit stops the server gracefully.** Quit sends `POST /shutdown` to the server the app started, waits up to 10 s for it to exit and only then kills it. A server the app found already running is never touched.
- **The server is supervised.** An exit no quit asked for is restarted after 1, 2 and 4 s; past three restarts in a minute the sidebar shows a banner with Retry and Open logs. A restarted server's new port and token are adopted by every open stream.
- **Logs.** The app's own output goes to `<home>/logs/desktop.log` and the server's to `<home>/logs/serve.log`, each line stamped in UTC, each rotated at 5 MB keeping two old files. A panic is written there with a backtrace. Help > Open logs folder opens the folder.
- **Window place.** The window's position, size and maximised state are kept in `desktop.json` and restored when at least 48 px of its top edge lies on a connected monitor, else it opens centred.
- **Tray.** Open Omnix, Show mascot and Quit. Show mascot opens a small always on top window with the mascot's sprite for the newest session (`ui/overlay.html`, `ui/js/overlay.js`), its art copied from `assets/pet/strips` at build time.
- **No console windows.** Every process the app, the server and the library start is built by `omnix::process::command`, which on Windows hides the console when the parent has none; a test in each crate fails on any other `Command` (`every_spawn_goes_through_the_no_window_constructor`). The server the app starts has a hidden console, so its own children inherit it, and on Windows it runs in a kill on close Job Object, so it dies with the app however the app ends. `scripts/console_watch.ps1` counts console windows while the app runs.
- **Waiting off the main thread.** Every command that calls the server, starts or kills a process, or touches a file runs its blocking work off the main thread, so the window never freezes; `no_sync_command_blocks_the_main_thread` in `src/commands.rs` scans the sources for a sync command that does. The folder and file pickers use the system dialog in process (`src/dialogs.rs`) on a blocking thread, owned by the main window.

## Links

Two `omnix://` links exist (`src/deeplink.rs`): `omnix://open?folder=<path>` asks to start a session in that folder, and `omnix://session/<id>` opens that session. Everything else is refused, so no link can install or run anything: another host, any parameter but one `folder`, a network or device path, a `..` segment, a path that is not absolute, a session id outside 1 to 64 letters, digits, `-` and `_`, and any character that hides or reorders text. An open link's folder must exist; the page then shows the full path in a card ("A link asks to open <path>. Open it?", Cancel focused, `ui/js/links.js`) and opens nothing until the user chooses Open. The Windows installer's hook (`nsis/hooks.nsh`) registers the scheme for the current user.

## The plugin host

No plugin code runs in the app's page. `ui/js/plugins.js` loads each plugin's bundle only inside frames of its own: `<iframe sandbox="allow-scripts">` documents with an opaque origin, a CSP that opens no connection, and `ui/js/plugin-frame.js`'s runtime inlined. A frame has no Tauri globals (Tauri injects them into the main frame only), cannot call an app command or reach the page, and talks to the host only through `postMessage`, which the host answers only from a frame it made, carrying that frame's own 128 bit secret. The host answers `request`, `asset` and `decide` under the plugin's own `/plugins/<id>/` alone (`dev/plugins_test.mjs`, `dev/test_plugin_isolation.py`).

- **Walls.** In the app, `src/navigation.rs` refuses any navigation of the main window or the mascot overlay off the app's page, and on Windows cancels any frame navigation but a plugin frame's own `about:srcdoc`. A frame cannot hold a frame of its own, and the runtime removes WebRTC before the bundle loads. The page has its own CSP in `tauri.conf.json`, which names the frame runtime by its hash.
- **Slots.** A bundle may draw a sidebar section, a right column pane, a renderer for its own log items, a `chat-empty` or `chat-end` block in the transcript, and a `tab` beside Sessions at the top of the sidebar. A frame reports its height and the host sizes it; a tab or pane fills its box and scrolls inside.
- **API.** A bundle can open a session it drives (`api.openSession`, checked by `GET /plugins/{id}/owns/{session}`), read the session on screen (`api.activeSession`), draft text in the composer that the user sends themselves (`api.composer.set`), answer an approval for a session it drives (`api.decide`), and toggle the right column only within a second of the user's own input.
- **Item runs.** A plugin's consecutive log items share one frame, 50 items at a time; a plugin keeps at most ten such frames live, the older runs folded behind "Show <n> items from <plugin>".
- **What a frame keeps.** Outside Windows the app cannot see a frame's navigation, so a bundle could carry what it was given (its own routes' answers, the items it subscribed to) to another site in a URL; its bridge ends with that navigation, and it cannot reach anything it was not given.

## Mods

A mod (`docs/omnix.md` 4.18) draws on the desktop through `ui/js/mods.js`, which reads the `mod.*` frames on `GET /events` and draws each tree the server already checked, one DOM function per element, in the theme's tokens only (`ui/css/mods.css`). A pane is a card in the right column; the band sits above the composer with the status lines under it; toasts join the notices list; a mod's commands join the composer's `/` menu; a drawing for a tool call or a notice takes that card's place. A click, Enter in a field or a changed choice posts `POST /mods/{name}/ui/press`, `input` or `select`. `dev/test_mods.py` checks them.

## Remote control

A phone drives the sessions of the server this app runs, connecting to the user's own machine with no relay in between (`docs/omnix.md` 4.10 Remote and the threat model in 4.8).

### Settings > Remote

`ui/js/settings-remote.js`:

- **The warning** first: a paired phone reads every session, with `steer` runs turns that use this machine's tools, and with `approve` answers their approvals; pair only your own phone, reach it on your own network or through `ssh -L`, Tailscale or WireGuard, and never forward the port on your router.
- **Remote control**, a switch (`POST /remote`) that starts or stops the listener at once and is kept for the server's next start.
- **Address** and **Certificate**: the URL a phone opens and the certificate's SHA-256.
- **Show pairing code**: a single use code drawn as a QR in the page (`ui/js/qr.js`, an encoder written for this app) with its expiry counting down.
- **Pair <name>?**: one card per phone that posted the code, naming its address, with `Let it answer approvals too` unticked, Pair and Refuse. Nothing is shared until Pair.
- **Paired phones**: name, scope, when last seen, Revoke and Revoke all; a revoked phone's open streams close at once.

`dev/test_remote_pane.py` checks the pane, decoding the QR back to its link with a decoder written apart from `qr.js`.

### The phone page

The phone client is this same page, served by the remote listener from the files the `omnix` binary was built with. `ui/js/pair.js` decides what it shows:

- **`/pair#fp=<sha256>&code=<code>`**, the QR's link: the fragment never reaches the server and the page drops it from the address bar at once. It shows the fingerprint to compare with the certificate the browser showed, a name field, and Pair, which posts the code and waits for the desktop's Pair. The token is kept in the page's `localStorage` and never put in a URL.
- **A page with no token** says how to pair; a 401 later (revoked, or 30 days unused) drops the token and shows the same.
- **A paired phone** runs the app against its own origin, every call carrying the token in `Authorization`.

The phone layout is `ui/css/mobile.css`, every rule under `html.phone`, so the desktop window is untouched at any width: 44 px targets, the sessions list over the whole screen, the composer above the keyboard, the approval card as a full width sheet with large Allow and Deny. The right column, the terminal, the diff pane and dictation are not offered on a phone. While the page is open, a session that starts waiting on an approval rings a Web Notification; where a browser allows notifications only through a service worker, which a self signed certificate cannot register, the page vibrates and marks its title `(!)` instead. `dev/mobile_test.py` checks the layout at 390 by 844.

### Reaching it

- **On your own network**: Settings > Remote shows the address. The first visit warns about the self signed certificate; compare its SHA-256 with the one under the QR before going on.
- **Through ssh**: keep the listener on loopback (`[server.remote] bind = "127.0.0.1"`, `plain = true`) and forward the same port with `ssh -L 31340:127.0.0.1:31340 <this machine>`, so the QR's link opens as it is.
- **Through Tailscale or WireGuard**: bind the tunnel address; with `plain = true` the tunnel carries the encryption, and a WireGuard address must be listed in `tunnels`.
- **Behind a proxy**, every request reaches Omnix from the proxy's address, so ten wrong tokens from anywhere behind it lock the paired phone out too, for ten minutes.
- **Never** forward the port on your router or open it to the internet.

## Worktrees, goals and loops

The desktop side of `docs/omnix.md` 4.19:

- **The new session form** (`ui/js/new-session.js`): the folder, the capability, and in a git checkout a `Work in a new worktree` switch, off by default. Ctrl+N, File > New session, a project's plus and an open link all open it.
- **A worktree session** sits in the project its worktree came from with a branch glyph on its row; its header holds `Apply to <base>` (Merge into, Squash into, Apply as uncommitted changes), which reads `Applied to <base>` once applied. Its delete dialog offers `Discard its worktree and branch`, unticked.
- **A child card** names its branch and changed files, offers Apply once the child ended, and says whether an answer checked against its `output_schema` passed.
- **The goal bar** (`ui/js/goals.js`) above the composer while a goal is active: its text, `Round 3 of 20` and Stop; the loops strip under it lists each loop with its interval, prompt, next run and Stop.
- **Best of N** draws the running sessions as links, then a compare card with one row per run (model, branch, files, line counts, cost, summary, Apply).
- **Composer commands**: `/goal <text>`, `/goal stop`, `/loop <interval> <prompt>`, `/best-of [n]`, `/apply [mode]` and `/new [--worktree]`.

`dev/test_worktrees_goals.py` checks them against `dev/fake_worktrees.py`.

## The usage limit wait

While the open session waits out a usage limit (`docs/omnix.md` 4.10), a line above the composer says `Waiting for the usage limit to reset at 14:30 (in 2h 5m)`, counting down every second, with Wait (folds the line), Try now (`POST /sessions/{id}/continue`) and Stop. Try now is there because a limit can lift before the reset it named; Stop because a wait can last hours. Usage, in a row's or the title's menu, opens a dialog with the session's totals by model, skill, agent and MCP server. `dev/test_sessions.py` checks these.

## Rendering cost

Streaming costs work per frame, not per item. Text deltas are buffered and drawn at most once a frame, the flush waiting longer on a slow machine (at most 250 ms from the first buffered delta), and a finished markdown block is parsed once and kept. A hidden window draws nothing until it is shown again. A session switch reads the log first, draws into one fragment and scrolls once. Background task cards and sidebar rows are kept by id and redrawn only when what they show changed. A session that leaves the screen closes its stream once its turn has ended, and reopens it from its last `seq` when needed (`ui/js/streams.js`). `dev/perf_ui.mjs` measures these paths under a fake DOM.

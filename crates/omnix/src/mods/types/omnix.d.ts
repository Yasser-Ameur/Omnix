// The API a mod sees in Omnix (docs/omnix.md 4.18), written for this cut:
// the events Omnix raises, the nouns on `$`, the elements a drawing uses,
// and the runtime shim. Omnix writes this file into every loaded mod as
// `.claude-plugin/types/claude-code/index.d.ts`, so a mod written for Claude
// Code type checks against it unchanged (Claude Code's own example mods pass
// `tsc` 5.9 clean against it). Hand written after Claude Code's documented
// contract; nothing copied.

declare module 'claude-code' {
  /** A JSON value: what crosses `$`, `$.state`, `$.store` and a drawing. */
  export type Json = null | boolean | number | string | Json[] | { [key: string]: Json };

  /** A value frozen to every depth, as `e` reaches a hook. */
  export type Frozen<T> = 0 extends 1 & T
    ? T
    : T extends (...args: never[]) => unknown
    ? T
    : T extends object
      ? { readonly [K in keyof T]: Frozen<T[K]> }
      : T;

  /** Values a mod keeps, keyed by mod name then key; mods merge into it. */
  export interface PluginState {}

  /** Nouns a mod adds in `engine.create`; mods merge into it. */
  export interface EngineInterface {}

  /** A `$.state` reference: a literal mod name and key, a family's `id`. */
  export type StateRef = { readonly plugin: string; readonly key: string; readonly id?: string };

  /** An atom: a reference with the value `read` answers while none is set. */
  export type Atom<T> = StateRef & { readonly initial: T; readonly shape?: string };

  /** A value computed from atoms, cached by their versions. */
  export type Derived<T> = { readonly compute: ($: Engine) => Promise<T> };

  /** A reference with its initial value: typed by `PluginState` when the mod declares its state there. */
  export function atom<P extends keyof PluginState, K extends keyof PluginState[P] & string>(
    ref: { readonly plugin: P; readonly key: K; readonly id?: string },
    initial: PluginState[P][K],
    options?: { shape?: string },
  ): Atom<PluginState[P][K]>;
  export function atom<T>(ref: StateRef, initial: T, options?: { shape?: string }): Atom<T>;
  /** A value computed from `sources`, recomputed when one's version moves. */
  export function derive<T>(sources: readonly (Atom<unknown> | StateRef | Derived<unknown>)[], fn: (...values: any[]) => T): Derived<T>;
  /** The member of `family` for the instance `e` names, keyed by `e.requestId`. */
  export function memberOf<T>(family: Atom<T>, e: { requestId: string }): Atom<T>;
  /** Reads a source through `$.state.get`; while a drawing renders, that subscribes it. */
  export function read<T>($: Engine, source: Atom<T> | Derived<T>): Promise<T>;
  export function read($: Engine, source: StateRef): Promise<Json | undefined>;
  /** Reads, applies `fn`, writes with `ifVersion`, retrying on a miss. */
  export function update<T>($: Engine, source: Atom<T>, fn: (value: T) => T): Promise<T>;

  /** Who raised an event: a mod and its tier, or the engine. */
  export type Origin = { readonly plugin: string; readonly tier: 'user' | 'builtin' | 'core' };

  /** Why a hook's `.catch` runs. */
  export type HookFailure = {
    readonly kind: 'throw' | 'timeout' | 're-entry';
    readonly message?: string;
    readonly budget?: number;
  };

  /** A hook's `next`: runs the hooks beneath, then the engine. */
  export interface Next<E, R> {
    (e: Frozen<E>): Promise<R>;
    /** The event raised. */
    readonly event: string;
    /** Who raised it. */
    readonly origin: Origin;
    /** Never aborted in this cut. */
    readonly signal: { readonly aborted: boolean };
    /** The hook's budget, in milliseconds. */
    readonly budget: { readonly ms: number; readonly remainingMs: number };
    /** Whether `pattern` names the event raised. */
    is(pattern: string): boolean;
    /** In a `.catch`: whether the hook had called `next`. */
    readonly called?: boolean;
    /** In a `.catch`: why it runs. */
    readonly error?: HookFailure;
  }

  /** A hook: answers the event's result, or what `next(e)` resolves to. */
  export type Hook<E, R> = ($: Engine, e: Frozen<E>, next: Next<E, R>) => R | Promise<R>;

  /** What `on` returns: a registration a `.catch` handler can join, once. */
  export interface Registration<E, R> {
    catch(handler: Hook<E, R>): Registration<E, R>;
  }

  /** A matcher: a partial of `e` at any depth; a leaf `===` or a RegExp tested as a string, a list any of. */
  export type Matcher = { readonly [key: string]: unknown };

  /** The events of this cut, their input and their result. */
  export interface Events {
    /** A session started in this server, once before its first prompt; `surface` the client's. */
    'session.start': [{ cwd: string | null; surface: string; isInteractive: boolean }, { cwd: string | null }];
    /** A session closed, was deleted, or the server stopped. */
    'session.end': [{ reason: string; sessionId: string; resume: boolean }, { sessionId: string }];
    /** A turn began with this text. */
    'turn.start': [{ text: string; turnId: string }, { turnId: string }];
    /** A turn ended; a differing `text` is shown beneath the answer. */
    'turn.complete': [
      { answer: string; durationMs: number; isAborted: boolean; turnId: string; usage?: Json; reason: 'answer' | 'aborted' | 'refusal' | 'error' },
      { text: string; usage?: Json },
    ];
    /** A prompt on its way to the model: rewrite `text`, add `context`, or answer `{ drop }`. */
    'prompt.submit': [
      { text: string; wait: boolean; origin: { kind: string; plugin?: string }; turnId?: string; context?: string[] },
      { text: string; context?: string[] } | { drop: string },
    ];
    /** The system prompt's sections, joined in the order answered. */
    'prompt.compose': [
      { model: string | null; sections: { id: string; text: string; scope: 'shared' | 'session' }[] },
      { sections: { id: string; text: string; scope: 'shared' | 'session' }[] },
    ];
    /** A tool call on the own loop, in Claude Code's name and input; the core is the whole gate. */
    'tool.call': [ToolCallInput, ToolCallResult];
    /** The permission verdict for a call; a mod only tightens it. `input` is the tool's own, `unknown` as Claude Code types it: the hook narrows it. `isReadOnly` is `true` on a call that only reads (a reader, an MCP tool marked `readOnlyHint`, a spawn), else absent; a `Bash` call is never marked in Omnix, which has not ported Claude Code's read only command check. An ask with `decider: 'person'` parks for a person's decision whatever auto mode or a rule says, and is refused with `reason` where nobody can be asked. */
    'tool.check': [
      { tool: string; input: unknown; tool_use_id?: string; isReadOnly?: true },
      { decision: 'allow' | 'ask' | 'deny'; reason?: string; decider?: 'person' },
    ];
    /** A tool's description as the model is offered it, asked once per session. */
    'tool.describe': [{ tool: string; description: string }, { description: string; isDeferred?: boolean }];
    /** A slash command a mod registered, run by the person or `$.command.run`. */
    'command.run': [
      { command: string; args: string; origin: { kind: string; plugin?: string }; presentation: { isFullscreen: boolean; columns: number } },
      { text?: string; context?: string[] },
    ];
    /** A registered command as the palettes list it; `isHidden` leaves it out. */
    'command.describe': [
      { command: string; description: string; argumentHint: string | null },
      { description: string; argumentHint?: string | null; isHidden?: boolean },
    ];
    /**
     * A child agent about to start; the spawn itself is the core. A hook rewrites `prompt`, `description`, `background` or `subagentType` (a
     * type the session may spawn and no mod hid, else refused; its isolation the call's own ask, else the steered type's file). `model` is
     * the agent's own (null for an untyped spawn) and pinned: Omnix's spawn takes no per call model. Every spawn carries the call's `cwd`,
     * resolved inside the session's folder, and the spawn's isolation (the call's ask, else its type's file), each when set, both pinned.
     */
    'agent.spawn': [
      { prompt: string; description: string; subagentType: string; model?: string | null; background: boolean; tool_use_id: string | null; cwd?: string; isolation?: 'worktree' },
      { model: string | null; agentId: string } | { deny: string },
    ];
    /** An agent type offered to the model; `isOffered: false` hides it. */
    'agent.offer': [{ agent: string; description: string; source: string; provider: string }, { isOffered: boolean }];
    /** A mod asking to load, judged by the mods admitted before it. */
    'plugin.register': [
      { name: string; tier: 'user'; root: string; version?: string; provenance: string; uses: Json },
      { allow: true } | { refuse: string },
    ];
    /** `$` being built: answer `{ ...built, noun }` to add a noun, never replace one. */
    'engine.create': [{ plugins: string[] }, { [noun: string]: unknown }];
    /** A read of a `$.state` value. */
    'state.get': [StateRef, { value: { value?: Json; version: number } } | { deny: string }];
    /** A write of a `$.state` value; only its owner writes. */
    'state.set': [StateRef & { value: Json; ifVersion?: number }, { value: { isSet: boolean; version: number } } | { deny: string }];
    /** A site to draw: answer a tree from `$.ui.resolve(e)`'s elements, or `next(e)` for the engine's own. */
    'ui.render': [RenderEvent, RenderElement];
    /** The element table a surface and site draw with, once each; answer `{ elements }` to narrow it. */
    'ui.resolve': [{ surface: string; component: string; elements: string[] }, { elements: string[] }];
    /** The person pressed a Button or a Link (`value` a link's address); `{ deny }` refuses. */
    'ui.press': [UiEventInput & { value?: string }, { value?: Json } | { deny: string }];
    /** The person typed in an Input (`kind` `change` or `submit`). */
    'ui.input': [UiEventInput & { value: string; kind: 'change' | 'submit' }, { value?: Json } | { deny: string }];
    /** The person chose an option of a Select. */
    'ui.select': [UiEventInput & { value: string }, { value?: Json } | { deny: string }];
    /** A tree a mod drew was refused; observe only. */
    'ui.fault': [{ plugin: string; component: string; requestId: string; surface: string; reason: string }, {}];
    /** A pane closing: by `$.ui.close`, or the person (`origin.kind` `person`, which `{ deny }` refuses). */
    'ui.close': [{ id: string; plugin?: string; origin?: { kind: string } }, { value?: Json } | { deny: string }];
  }

  /** What a terminal measured; the desktop sends none. A terminal reads its rows but never sends them in this cut, so `rows` is absent. */
  export type RenderViewport = { columns: number; rows?: number; isFullscreen: boolean };

  /** `ui.render`'s input: the site, its request, the client's surface and the site's props. */
  export type RenderEvent = {
    component: string;
    requestId: string;
    surface: string;
    props: { [key: string]: unknown };
    viewport?: RenderViewport;
  };

  /** A press, an input or a select: the drawing's handle and site. */
  export type UiEventInput = {
    plugin: string;
    element: number;
    component: string;
    requestId: string;
    surface: string;
    origin: { kind: string };
  };

  /**
   * The inputs of the tools Omnix maps to Claude Code's names, as Claude Code's `BuiltinToolInputs`. A field Omnix builds is typed (a
   * `Bash` command joined from its words, a `Read` or `Edit` path made absolute in forward slashes, an `Edit` or `Write` patch's text);
   * a field Omnix passes on as the model sent it is `unknown`, unchecked until the tool runs. A `PowerShell` call reaches a mod as `Bash`;
   * a `MultiEdit` never does, Omnix's patch reaching it as `Edit` and `Write`. `Read` and `Edit` always carry their built fields, as
   * Claude Code's do: empty for a call that named no path, or a patch that does not parse.
   */
  export interface BuiltinToolInputs {
    /** A command, and a job call's own fields as the model sent them. */
    Bash: { command: string; background?: unknown; job_id?: unknown; stop?: unknown; timeout_secs?: unknown };
    /** A path, and the range as the model sent it. */
    Read: { file_path: string; offset?: unknown; limit?: unknown };
    /** One file a patch writes. */
    Edit: { file_path: string; old_string: string; new_string: string };
    Write: { file_path: string; content: string };
    /** One child's `prompt`, or a batch's `tasks` with none, every field as the model sent it (the spawn checks them after the hooks). */
    Agent: {
      prompt?: unknown;
      tasks?: unknown;
      description?: unknown;
      subagent_type?: unknown;
      isolation?: unknown;
      run_in_background?: unknown;
    };
    /** Omnix's own search fields, as the model sent them, unchecked until the tool runs. */
    Grep: { pattern?: unknown; path?: unknown; regex?: unknown; max_lines?: unknown; response_format?: unknown };
    /** Omnix's own listing fields, as the model sent them, unchecked until the tool runs. */
    Glob: { path?: unknown; depth?: unknown; response_format?: unknown };
  }

  /** A tool name with no Claude Code spelling: an MCP tool's (`mcp__<server>__<tool>`) or one of Omnix's own, each opening in lower case. */
  export type UnmappedToolName = `${'a' | 'b' | 'c' | 'd' | 'e' | 'f' | 'g' | 'h' | 'i' | 'j' | 'k' | 'l' | 'm' | 'n' | 'o' | 'p' | 'q' | 'r' | 's' | 't' | 'u' | 'v' | 'w' | 'x' | 'y' | 'z'}${string}`;

  /** `tool.call`'s input: the tool's Claude Code name, its call id and its input spread beside them; a mapped tool's fields typed (a matcher `{ tool: 'Edit' }` or a test `e.tool === 'Bash'` narrows `e` to it), an unmapped tool's `unknown`. */
  export type ToolCallInput =
    | { [T in keyof BuiltinToolInputs]: { tool: T; tool_use_id: string; agentId?: string } & BuiltinToolInputs[T] }[keyof BuiltinToolInputs]
    | { tool: UnmappedToolName; tool_use_id: string; agentId?: string; [argument: string]: unknown };

  /** `e` narrowed by a matcher naming one `tool`. */
  export type NarrowByTool<E, M> = M extends { readonly tool: infer T extends string }
    ? [Extract<E, { tool: T }>] extends [never]
      ? E
      : Extract<E, { tool: T }>
    : E;

  /** `tool.call`'s result: the engine's, a hook's own `{ result }`, or a refusal. */
  export type ToolCallResult =
    | { ref: string; result: Json; text: string; isError: boolean; deny?: undefined }
    | { result: Json; text?: string; isError?: boolean; deny?: undefined }
    | { deny: string; isError?: undefined };

  /** A settings hook event raised as `classic.<Event>`: `e` is its stdin JSON. */
  export type ClassicEvent =
    | 'SessionStart' | 'UserPromptSubmit' | 'PreToolUse' | 'PermissionRequest' | 'PostToolUse'
    | 'PostToolUseFailure' | 'Stop' | 'SubagentStart' | 'SubagentStop' | 'Notification'
    | 'PreCompact' | 'PostCompact' | 'SessionEnd' | 'StopFailure' | 'PostToolBatch' | 'InstructionsLoaded'
    | 'PermissionDenied' | 'CwdChanged' | 'FileChanged' | 'PreModelSwitch' | 'PostModelSwitch'
    | 'ApprovalRequested' | 'ApprovalResolved';

  /** A `classic.<Event>` hook's `e`: the settings hook's stdin JSON (`tool_name`, `tool_input` and the rest), each field the hook's to read. */
  export type ClassicInput = { [key: string]: any };

  /** What a `classic.<Event>` hook answers: what a command hook would print, or Claude Code's shorthands. */
  export type ClassicResult = { [key: string]: Json };

  /** Registers a hook: `on(event, hook)` or `on(event, matcher, hook)`. */
  export interface On {
    <K extends keyof Events>(event: K, hook: Hook<Events[K][0], Events[K][1]>): Registration<Events[K][0], Events[K][1]>;
    <K extends keyof Events, const M extends Matcher>(
      event: K,
      matcher: M,
      hook: Hook<NarrowByTool<Events[K][0], M>, Events[K][1]>,
    ): Registration<NarrowByTool<Events[K][0], M>, Events[K][1]>;
    (event: `classic.${ClassicEvent}`, hook: Hook<ClassicInput, ClassicResult>): Registration<ClassicInput, ClassicResult>;
    (event: `classic.${ClassicEvent}`, matcher: Matcher, hook: Hook<ClassicInput, ClassicResult>): Registration<ClassicInput, ClassicResult>;
    (event: string, hook: Hook<any, any>): Registration<any, any>;
    (event: string, matcher: Matcher, hook: Hook<any, any>): Registration<any, any>;
  }

  /** The options `register` receives: `userConfig`'s defaults. */
  export type PluginOptions = { readonly [key: string]: Json };

  /** What the module exports. */
  export type Register = (on: On, options: PluginOptions) => unknown;

  /** A registered tool's spec. */
  export type ToolSpec = { name: string; description: string; inputSchema?: { [key: string]: Json }; isDeferred?: boolean };

  /** A registered command's spec. */
  export type CommandSpec = { name: string; description: string; argumentHint?: string; immediate?: true };

  /** One entry `$.fs.list` answers. */
  export type FsEntry = { name: string; kind: 'file' | 'dir' | 'other'; size: number; mtimeMs: number; isLink: boolean };

  /** What `$.process.run` answers. */
  export type ProcessRunResult = { exitCode: number; stdout: string; stderr: string; isStdoutTruncated: boolean; isStderrTruncated: boolean };

  /** What `$.http.fetch` answers. */
  export type HttpResponse = { status: number; ok: boolean; headers: { [name: string]: string }; text: string };

  /** What `$.model.complete` answers: always a result. */
  export type ModelCompleteResult =
    | { isAnswered: true; text: string; usage?: Json }
    | { isAnswered: false; reason: string };

  /**
   * A pane's arguments: `id` is this mod's own (another mod's pane of the
   * same id is another pane); `focus` asks for the keys (granted while the
   * prompt has them over an empty composer); `closeOnEscape` lets Esc close
   * it; `holdToasts` keeps every toast waiting while it is open; `rows` the
   * inline body rows wanted on a narrow terminal, `columns` the docked
   * width wanted (20 to half the terminal), each up to what the layout
   * spares.
   */
  export type PaneOpenArgs = { id: string; title?: string; focus?: true; closeOnEscape?: true; holdToasts?: true; rows?: number; columns?: number };

  /** A pane as `$.ui.panes()` lists it; `isFocused` is always false (the client holds the keys, the server never sees them). */
  export type UiPane = { id: string; title: string; isShown: boolean; isFocused: boolean; isPlaced: boolean };

  /** A drawing: an element, its props and children. */
  export type RenderElement = { type: string; props: { [key: string]: unknown }; children: (RenderElement | string)[] };

  /** An element constructor `$.ui.resolve(e)` hands a drawing. */
  export type ElementOf<P> = (props: P, ...children: unknown[]) => RenderElement;

  /** Shared style props of a Box or a Text. */
  export type Style = {
    color?: string; backgroundColor?: string; dimColor?: boolean; bold?: boolean; italic?: boolean;
    underline?: boolean; strikethrough?: boolean;
  };

  /** The elements of a surface: six everywhere, `Input` and `Select` on the terminal and the desktop. */
  export type Elements = {
    /** A flex container; `h.Fragment` is a column Box. */
    Box: ElementOf<{
      key?: string; hover?: Style; flexDirection?: 'row' | 'column' | 'row-reverse' | 'column-reverse';
      flexGrow?: number; flexShrink?: number; flexWrap?: 'wrap' | 'nowrap'; alignItems?: string; alignSelf?: string;
      justifyContent?: string; gap?: number; columnGap?: number; rowGap?: number; width?: number | string; height?: number | string;
      minWidth?: number; minHeight?: number; margin?: number; marginX?: number; marginY?: number; marginTop?: number;
      marginBottom?: number; marginLeft?: number; marginRight?: number; padding?: number; paddingX?: number; paddingY?: number;
      paddingTop?: number; paddingBottom?: number; paddingLeft?: number; paddingRight?: number;
      borderStyle?: 'single' | 'double' | 'round' | 'bold' | 'classic'; borderColor?: string; borderDimColor?: boolean;
      backgroundColor?: string; overflow?: 'visible' | 'hidden'; display?: 'flex' | 'none';
    }>;
    /** Styled text; its children are strings. */
    Text: ElementOf<Style & { key?: string; hover?: Style; wrap?: 'wrap' | 'truncate' }>;
    /** A pressable leaf drawn `[ label ]` on the terminal. */
    Button: ElementOf<{ key?: string; label?: string; hotkey?: string; variant?: 'primary' | 'secondary'; role?: 'dismiss'; autoFocus?: boolean; dimColor?: boolean; hover?: Style; onPress?: () => unknown }>;
    /** An `https`, `http` or `mailto` address the person can open (any other refuses the tree), shown as `label` or its text; a leaf. */
    Link: ElementOf<{ key?: string; href: string; label?: string; onLinkPress?: (e: { href: string }) => unknown }>;
    /** A monospace block of `source` (or its text), a diff with `format: 'diff'`; a leaf. */
    Code: ElementOf<{ key?: string; source?: string; language?: string; format?: 'diff'; path?: string; startLine?: number }>;
    /** Markdown `source` (or its text), drawn by the client's own renderer; a leaf. */
    Markdown: ElementOf<{ key?: string; source?: string; pressableLinks?: boolean; onLinkPress?: (e: { href: string }) => unknown }>;
    /** A text field on the terminal and the desktop; a leaf. */
    Input?: ElementOf<{ key: string; label?: string; placeholder?: string; value?: string; submitLabel?: string; autoFocus?: boolean; onInput?: (e: { value: string }) => unknown; onSubmit?: (e: { value: string }) => unknown }>;
    /** A choice of options on the terminal and the desktop; a leaf. */
    Select?: ElementOf<{ key: string; label?: string; options: { value: string; label: string }[]; value?: string; autoFocus?: boolean; onSelect?: (e: { value: string }) => unknown }>;
  };

  /** `$`: everything outside the module, each call an event the other mods' hooks see. */
  export interface Engine extends EngineInterface {
    /** This mod: its manifest name and its folder, absolute. */
    readonly plugin: { readonly name: string; readonly root: string };
    /** Drawing and telling the person: panes, the status line, toasts, log rows and the element table. */
    readonly ui: {
      open(args: PaneOpenArgs): Promise<{ isPlaced: true } | { isPlaced: false; reason: string }>;
      close(args: { id: string }): Promise<void>;
      panes(): Promise<UiPane[]>;
      status(text: string | undefined): Promise<void>;
      /** A toast for `timeoutMs` (4,000 by default, held to 500 to 60,000); five a second per mod, a sixth rejects. */
      toast(text: string, options?: { timeoutMs?: number }): Promise<void>;
      log(text: string, options?: { to?: 'transcript' | 'debug' }): Promise<void>;
      invalidate(event: string): Promise<void>;
      resolve(e: { surface?: string }): Elements;
    };
    /** Values the host keeps for the server's life, across reloads; only the user writes one. */
    readonly state: {
      get(ref: StateRef): Promise<{ value?: Json; version: number }>;
      set(ref: StateRef, value: Json, options?: { ifVersion?: number }): Promise<{ isSet: boolean; version: number }>;
    };
    /** The mod's own JSON file, kept across reloads and restarts, 4 MiB in all. */
    readonly store: {
      get(key: string): Promise<Json | undefined>;
      set(key: string, value: Json): Promise<void>;
      delete(key: string): Promise<void>;
      keys(): Promise<string[]>;
    };
    /** Time: `now`, `sleep` (counts against the hook's budget), and timers that are dispatches. */
    readonly clock: {
      now(): Promise<number>;
      sleep(ms: number): Promise<void>;
      after(ms: number, fn: () => unknown): { cancel(): void };
      every(ms: number, fn: () => unknown): { cancel(): void };
    };
    /** The session's tools: list, call through the gate, check, and register a tool of the mod's own. */
    readonly tool: {
      list(): Promise<{ name: string; description: string }[]>;
      call(input: ToolCallInput | { tool: string; [arg: string]: Json }): Promise<ToolCallResult>;
      check(input: { tool: string; input: { [key: string]: Json } }): Promise<{ decision: 'allow' | 'ask' | 'deny'; reason?: string; decider?: 'person' }>;
      register(spec: ToolSpec): Promise<{ tool: string }>;
    };
    /** Slash commands: list, register one (`immediate` is accepted and ignored in Omnix), run one. */
    readonly command: {
      list(): Promise<{ name: string; description: string; argumentHint?: string; mod: string }[]>;
      register(spec: CommandSpec): Promise<void>;
      run(input: { command: string; args?: string }): Promise<{ text?: string }>;
    };
    /** The session the dispatch belongs to; a timer's has none and these reject. */
    readonly session: {
      id(): Promise<string>;
      cwd(): Promise<string>;
      root(): Promise<string>;
      model(): Promise<string | null>;
      turns(): Promise<number>;
      messages(): Promise<{ role: 'user' | 'assistant'; text: string; toolUses: Json[] }[]>;
      usage(): Promise<{ input: number; output: number; cache_read: number; cache_write: number; reasoning: number; cost_usd: number | null }>;
    };
    /** The running turn: `abort` it by its id. */
    readonly turn: { abort(input: { turnId: string }): Promise<void> };
    /** A prompt of the mod's own, its own turn once the session is idle. */
    readonly prompt: { submit(input: { text: string }): Promise<{ turnId: string }> };
    /** One tool-less completion on the cheapest API candidate, logged and priced to the session. */
    readonly model: { complete(request: { model?: string; prompt: string; system?: string; maxTokens?: number }): Promise<ModelCompleteResult> };
    /** Child agents of the session: spawn one in the background, list them. */
    readonly agent: {
      spawn(input: { prompt: string; description?: string; subagentType?: string; cwd?: string; isolation?: 'worktree' }): Promise<{ model: string | null; agentId: string }>;
      list(): Promise<{ id: string; description: string; subagentType: string; state: string }[]>;
    };
    /** Files under the session's folder or the mod's own, 4 MiB a read or a write. */
    readonly fs: {
      read(path: string, options?: { as?: 'text' }): Promise<string>;
      read(path: string, options: { as: 'bytes' }): Promise<{ base64: string }>;
      write(path: string, text: string): Promise<void>;
      list(path?: string): Promise<FsEntry[]>;
      exists(path: string): Promise<boolean>;
      remove(path: string): Promise<void>;
    };
    /** A program run with no shell under the session's sandbox and permission rules. */
    readonly process: { run(argv: string[], options?: { cwd?: string; env?: { [name: string]: string | null }; stdin?: string; timeoutMs?: number }): Promise<ProcessRunResult> };
    /** One HTTP request, never to this machine or a private address, no credential header. */
    readonly http: { fetch(url: string, options?: { method?: string; headers?: { [name: string]: string }; body?: string }): Promise<HttpResponse> };
    /** The settings files as held: `user`, `project` or `local`. */
    readonly settings: { read(options?: { source?: 'user' | 'project' | 'local' }): Promise<{ [key: string]: Json }> };
    /** Environment variables: a secret reads `null`; `set` reaches only the session's later children. */
    readonly env: { get(name: string): Promise<string | null>; set(name: string, value: string | undefined): Promise<void> };
  }
}

/** The JSX factory: `h(Box, props, ...children)`; `h.Fragment` is a column. */
declare function h(type: unknown, props: unknown, ...children: unknown[]): import('claude-code').RenderElement;
declare namespace h {
  const Fragment: unknown;
}
/** JSX's types: tags are element constructors, never strings. */
declare namespace JSX {
  type Element = import('claude-code').RenderElement;
  interface IntrinsicElements {}
}
/** The mods log (`serve.log` or stderr). */
declare const console: { log(...a: unknown[]): void; info(...a: unknown[]): void; warn(...a: unknown[]): void; error(...a: unknown[]): void; debug(...a: unknown[]): void };

/** The harness `omnix mods test` gives a mod's `*.test.ts` files. */
declare module 'claude-code/test' {
  import type { Json, RenderElement } from 'claude-code';
  /** Registers a test; `fn` may return a promise. */
  export function test(name: string, fn: () => unknown): void;
  /** An assertion on `actual`. */
  export function expect(actual: unknown): {
    /** `Object.is` equality. */
    toBe(expected: unknown): void;
    /** Deep equality of JSON values, key order ignored. */
    toEqual(expected: unknown): void;
    /** A string holding `item`, or a list holding a deep equal of it. */
    toContain(item: unknown): void;
    /** `actual` is `undefined`. */
    toBeUndefined(): void;
  };
  /** A small engine over the mod's own `register`, with a fake `$` recording every call. */
  export function engine(options?: { surface?: string; cwd?: string }): {
    /** Raises `event` through the mod's hooks; `core` answers in the engine's place (by default an answer of the event's own shape). */
    dispatch(event: string, e: any, core?: (e: any) => unknown): Promise<any>;
    /** What a `ui.render` hook drew last for a component and request. */
    ui: { rendered(component: string, requestId: string): RenderElement | undefined };
    /** The fake `$.state`: a value by its reference. */
    state: { get(ref: { plugin: string; key: string; id?: string }): any };
    /** The fake `$.store`, in the order its keys were set. */
    store: Map<string, Json>;
    /** Every call the mod made on `$`, in order. */
    calls: { op: string; args: Json[] }[];
  };
}

/** `omnix/test` is `claude-code/test`. */
declare module 'omnix/test' {
  export * from 'claude-code/test';
}

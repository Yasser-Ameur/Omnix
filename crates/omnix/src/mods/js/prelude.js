// The environment every mod starts in (docs/omnix.md 4.18): the globals a
// hooks module may use (`h`, with `h.Fragment`, for JSX, and `console`), and the
// engine's own side of a dispatch, which this script returns to the host and
// never leaves on `globalThis`. Written for Omnix after Claude Code's
// documented mod contract, no code copied.
(() => {
  'use strict';
  const host = globalThis.__omnix_host;
  delete globalThis.__omnix_host;

  const ELEMENT = Symbol.for('omnix.element');
  const timers = new Map();
  // Functions an answer handed the host (a noun's methods), by id.
  const handles = new Map();
  let nextHandle = 1;

  const deepFreeze = (value) => {
    if (value !== null && typeof value === 'object' && !Object.isFrozen(value)) {
      Object.freeze(value);
      for (const key of Object.keys(value)) deepFreeze(value[key]);
    }
    return value;
  };

  // The thrown value as the report line wants it: the message, then the
  // first line of its stack.
  const describe = (err) => {
    if (err instanceof Error) {
      const at = String(err.stack || '')
        .split('\n')
        .map((line) => line.trim())
        .find((line) => line.startsWith('at '));
      return JSON.stringify({ message: `${err.name}: ${err.message}`, at: at || null });
    }
    let text;
    try {
      text = typeof err === 'string' ? err : JSON.stringify(err);
    } catch (_) {
      text = String(err);
    }
    return JSON.stringify({ message: `threw ${text}`, at: null });
  };

  const fail = (reason) => new Error(reason);

  // JSX, the classic runtime: a tag is an element constructor from
  // `$.ui.resolve(e)` or a function component.
  function h(type, props, ...children) {
    const kids = children
      .flat(Infinity)
      .filter((c) => c !== null && c !== undefined && c !== false && c !== true && c !== '')
      .map((c) => (typeof c === 'number' ? String(c) : c));
    if (type === Fragment) return { type: 'Fragment', props: {}, children: kids };
    if (typeof type === 'function' && type[ELEMENT]) {
      return { type: type[ELEMENT], props: props == null ? {} : { ...props }, children: kids };
    }
    if (typeof type === 'function') return type({ ...(props || {}), children: kids });
    throw new TypeError(`a JSX tag is an element $.ui.resolve(e) returned, not ${String(type)}`);
  }
  function Fragment() {}
  h.Fragment = Fragment;
  Object.freeze(h);

  const element = (name) => {
    const make = function (props, ...children) {
      return h(make, props, ...children);
    };
    Object.defineProperty(make, 'name', { value: name });
    make[ELEMENT] = name;
    return Object.freeze(make);
  };
  const ALL = ['Box', 'Text', 'Button', 'Link', 'Code', 'Markdown'];
  const INPUTS = ['Input', 'Select'];
  const tables = {};
  for (const surface of ['terminal', 'desktop']) {
    const names = ALL.concat(INPUTS);
    const table = {};
    for (const name of names) table[name] = element(name);
    tables[surface] = Object.freeze(table);
  }

  const text = (args) =>
    args
      .map((a) => {
        if (typeof a === 'string') return a;
        try {
          return JSON.stringify(a);
        } catch (_) {
          return String(a);
        }
      })
      .join(' ');
  const console = Object.freeze({
    log: (...a) => host.log('log', text(a)),
    info: (...a) => host.log('info', text(a)),
    warn: (...a) => host.log('warn', text(a)),
    error: (...a) => host.log('error', text(a)),
    debug: (...a) => host.log('debug', text(a)),
  });

  Object.defineProperty(globalThis, 'h', { value: h, enumerable: false });
  // `Atomics.wait` blocks the thread with no interrupt check, so neither it
  // nor the shared memory it waits on exists here.
  delete globalThis.Atomics;
  delete globalThis.SharedArrayBuffer;
  Object.defineProperty(globalThis, 'console', { value: console, enumerable: false });
  // No code generation from a string, as in Claude Code's mod environment.
  const refuse = function () {
    throw new EvalError('code generation from a string is not available to a mod');
  };
  globalThis.eval = refuse;
  for (const fn of [function () {}, async function () {}, function* () {}, async function* () {}]) {
    Object.defineProperty(Object.getPrototypeOf(fn), 'constructor', { value: refuse });
  }
  globalThis.Function = refuse;

  // An answer as the host reads it: JSON, a function dropped, or with
  // `keep` kept here and sent as `{ __handle: id }`.
  const encode = (value, keep) => {
    if (value === undefined) return undefined;
    return JSON.stringify(value, (key, v) => {
      if (typeof v !== 'function') return v;
      if (!keep) return undefined;
      const id = nextHandle++;
      handles.set(id, v);
      return { __handle: id };
    });
  };

  const makeNext = (inv, nx) => {
    const next = function next(e) {
      if (e === undefined) return Promise.reject(fail(`next() needs the event: ${nx.hook}`));
      let json;
      try {
        json = JSON.stringify(e);
      } catch (err) {
        return Promise.reject(err);
      }
      return new Promise((res, rej) => host.next(inv, json, res, (m) => rej(fail(m))));
    };
    next.event = nx.event;
    next.origin = Object.freeze(nx.origin);
    next.signal = Object.freeze({
      aborted: false,
      reason: undefined,
      addEventListener() {},
      removeEventListener() {},
      throwIfAborted() {},
    });
    next.budget = Object.freeze({ ms: nx.ms, remainingMs: nx.ms });
    if (nx.catch) {
      next.called = nx.called;
      next.error = deepFreeze(nx.error);
    }
    next.is = (pattern) => host.sync('pattern', JSON.stringify([pattern, nx.event])) === 'true';
    return Object.freeze(next);
  };

  // A matcher: a partial of `e` at any depth; a leaf is `===` or a RegExp
  // tested as a string; an array is any of; an object a partial.
  const matches = (m, e) => {
    if (m === undefined) return true;
    if (m instanceof RegExp) {
      m.lastIndex = 0;
      return e !== undefined && m.test(typeof e === 'string' ? e : String(e));
    }
    if (Array.isArray(m)) return m.some((one) => matches(one, e));
    if (m !== null && typeof m === 'object') {
      if (e === null || typeof e !== 'object') return false;
      return Object.keys(m).every((k) => matches(m[k], e[k]));
    }
    return m === e;
  };
  const matcherKey = (m) =>
    m === undefined
      ? ''
      : JSON.stringify(m, (k, v) => (v instanceof RegExp ? `/${v.source}/${v.flags}` : v));

  const encodeArgs = (args) =>
    JSON.stringify(args, (k, v) => (typeof v === 'function' ? undefined : v));

  const makeDollar = (infoJson) => {
    const info = JSON.parse(infoJson);
    const call =
      (op) =>
      (...args) =>
        new Promise((res, rej) =>
          host.call(
            op,
            encodeArgs(args),
            (v) => res(v !== null && typeof v === 'object' && v.__omnix_undefined === true ? undefined : v),
            (m) => rej(fail(m)),
          ),
        );
    const timer = (kind) => (ms, fn) => {
      if (typeof fn !== 'function') throw new TypeError(`$.clock.${kind} needs a function`);
      const id = Number(host.sync(`clock.${kind}`, JSON.stringify([ms])));
      timers.set(id, fn);
      return Object.freeze({
        cancel() {
          timers.delete(id);
          host.sync('clock.cancel', JSON.stringify([id]));
        },
      });
    };
    const $ = {
      plugin: { name: info.name, root: info.root },
      ui: {
        open: call('ui.open'),
        close: call('ui.close'),
        panes: call('ui.panes'),
        status: call('ui.status'),
        toast: call('ui.toast'),
        log: call('ui.log'),
        invalidate: call('ui.invalidate'),
        resolve: (e) => {
          const surface = e && typeof e.surface === 'string' ? e.surface : 'desktop';
          return tables[surface] || tables.desktop;
        },
      },
      state: { get: call('state.get'), set: call('state.set') },
      store: {
        get: call('store.get'),
        set: call('store.set'),
        delete: call('store.delete'),
        keys: call('store.keys'),
      },
      clock: {
        now: call('clock.now'),
        sleep: call('clock.sleep'),
        after: timer('after'),
        every: timer('every'),
      },
      tool: {
        list: call('tool.list'),
        call: call('tool.call'),
        check: call('tool.check'),
        register: call('tool.register'),
      },
      command: {
        list: call('command.list'),
        register: call('command.register'),
        run: call('command.run'),
      },
      session: {
        id: call('session.id'),
        cwd: call('session.cwd'),
        root: call('session.root'),
        model: call('session.model'),
        turns: call('session.turns'),
        messages: call('session.messages'),
        usage: call('session.usage'),
      },
      turn: { abort: call('turn.abort') },
      prompt: { submit: call('prompt.submit') },
      model: { complete: call('model.complete') },
      agent: { spawn: call('agent.spawn'), list: call('agent.list') },
      fs: {
        read: call('fs.read'),
        write: call('fs.write'),
        list: call('fs.list'),
        exists: call('fs.exists'),
        remove: call('fs.remove'),
      },
      process: { run: call('process.run') },
      http: { fetch: call('http.fetch') },
      settings: { read: call('settings.read') },
      env: { get: call('env.get'), set: call('env.set') },
    };
    for (const noun of info.nouns || []) {
      const methods = {};
      for (const method of noun.methods) methods[method] = call(`${noun.name}.${method}`);
      $[noun.name] = methods;
    }
    for (const key of Object.keys($)) Object.freeze($[key]);
    return Object.freeze($);
  };

  const internal = {
    register(exports, optionsJson) {
      if (!exports || typeof exports.register !== 'function') {
        throw new Error('the module exports no `register` function');
      }
      const regs = [];
      const seen = new Set();
      let open = true;
      const on = (pattern, a, b) => {
        if (!open) throw new Error('on() was called after register() returned');
        const [matcher, hook] = typeof a === 'function' ? [undefined, a] : [a, b];
        if (typeof pattern !== 'string') throw new TypeError('on() needs an event name');
        if (typeof hook !== 'function') throw new TypeError(`on('${pattern}') needs a hook function`);
        const key = `${pattern} ${matcherKey(matcher)}`;
        if (seen.has(key)) {
          throw new Error(`on('${pattern}') is registered twice with one matcher`);
        }
        seen.add(key);
        const reg = { pattern, matcher, hook, handler: undefined };
        regs.push(reg);
        const registration = {
          catch(handler) {
            if (!open) throw new Error('.catch() was called after register() returned');
            if (pattern === 'engine.create') throw new Error('engine.create takes no .catch()');
            if (typeof handler !== 'function') throw new TypeError('.catch() needs a function');
            if (reg.handler) throw new Error(`on('${pattern}') already has a .catch()`);
            reg.handler = handler;
            return registration;
          },
        };
        return Object.freeze(registration);
      };
      exports.register(on, deepFreeze(JSON.parse(optionsJson)));
      open = false;
      return regs.map((r) => ({
        pattern: r.pattern,
        matcher: r.matcher,
        hook: r.hook,
        handler: r.handler,
      }));
    },

    invoke(inv, fn, $, eJson, nxJson) {
      const nx = JSON.parse(nxJson);
      const e = deepFreeze(JSON.parse(eJson));
      const next = makeNext(inv, nx);
      let r;
      try {
        r = fn($, e, next);
      } catch (err) {
        host.settle(inv, false, describe(err));
        return;
      }
      Promise.resolve(r).then(
        (v) => {
          let out;
          try {
            out = encode(v, nx.keep);
          } catch (err) {
            host.settle(inv, false, describe(err));
            return;
          }
          host.settle(inv, true, out);
        },
        (err) => host.settle(inv, false, describe(err)),
      );
    },

    // A timer's function, or a kept function (a noun's method) given its
    // argument, run as one piece of work whose end and answer the host is
    // told.
    run(inv, kind, id, argJson) {
      const fn = kind === 'timer' ? timers.get(id) : handles.get(id);
      if (typeof fn !== 'function') {
        host.settle(inv, true, 'null');
        return;
      }
      let r;
      try {
        r = argJson === undefined ? fn() : fn(deepFreeze(JSON.parse(argJson)));
      } catch (err) {
        host.settle(inv, false, describe(err));
        return;
      }
      Promise.resolve(r).then(
        (v) => {
          let out;
          try {
            out = encode(v);
          } catch (_) {
            out = undefined;
          }
          host.settle(inv, true, out === undefined ? 'null' : out);
        },
        (err) => host.settle(inv, false, describe(err)),
      );
    },

    forget(kind, id) {
      (kind === 'timer' ? timers : handles).delete(id);
    },

    matches(m, eJson) {
      return matches(m, JSON.parse(eJson));
    },

    makeDollar,
  };
  return Object.freeze(internal);
})();

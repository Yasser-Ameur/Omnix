// The test harness `omnix mods test` gives a mod's *.test.ts files under
// the names 'omnix/test' and 'claude-code/test' (docs/omnix.md 4.18): test,
// expect, and engine(), a small engine over the mod's own register with a
// fake `$` that records every call. Kept small; it is for the mod's author,
// not a framework. Written for Omnix; nothing copied.
const host = globalThis.__omnix_test;
const ELEMENT = Symbol.for('omnix.element');
const tests = [];

const show = (v) => {
  try {
    return JSON.stringify(v);
  } catch (_) {
    return String(v);
  }
};
const canon = (v) =>
  JSON.stringify(v, (k, x) =>
    x && typeof x === 'object' && !Array.isArray(x)
      ? Object.fromEntries(Object.keys(x).sort().map((key) => [key, x[key]]))
      : x,
  );

export function test(name, fn) {
  tests.push({ name: String(name), fn });
}

export function expect(actual) {
  const fail = (what) => {
    throw new Error(`expected ${show(actual)} ${what}`);
  };
  return Object.freeze({
    toBe(expected) {
      if (!Object.is(actual, expected)) fail(`to be ${show(expected)}`);
    },
    toEqual(expected) {
      if (canon(actual) !== canon(expected)) fail(`to equal ${show(expected)}`);
    },
    toContain(item) {
      const found =
        typeof actual === 'string'
          ? actual.includes(item)
          : Array.isArray(actual) && actual.some((x) => canon(x) === canon(item));
      if (!found) fail(`to contain ${show(item)}`);
    },
    toBeUndefined() {
      if (actual !== undefined) fail('to be undefined');
    },
  });
}

const patternMatches = (pattern, event) => {
  if (pattern.startsWith('!')) return !patternMatches(pattern.slice(1), event);
  if (pattern === '*') return true;
  if (pattern.endsWith('.*')) return event.startsWith(pattern.slice(0, -1));
  return pattern === event;
};
const matches = (m, e) => {
  if (m === undefined) return true;
  if (m instanceof RegExp) return e !== undefined && m.test(String(e));
  if (Array.isArray(m)) return m.some((one) => matches(one, e));
  if (m !== null && typeof m === 'object') {
    if (e === null || typeof e !== 'object') return false;
    return Object.keys(m).every((k) => matches(m[k], e[k]));
  }
  return m === e;
};
const freeze = (v) => {
  if (v !== null && typeof v === 'object' && !Object.isFrozen(v)) {
    Object.freeze(v);
    for (const k of Object.keys(v)) freeze(v[k]);
  }
  return v;
};
const element = (name) => {
  const make = (props, ...children) => h(make, props, ...children);
  make[ELEMENT] = name;
  return Object.freeze(make);
};
const ELEMENTS = ['Box', 'Text', 'Button', 'Link', 'Code', 'Markdown'];

// What the engine answers once every hook passed `e` on, by event.
const coreOf = (event, e) => {
  switch (event) {
    case 'tool.call':
      return { ref: e.tool_use_id, result: null, text: '', isError: false };
    case 'tool.check':
      return { decision: 'allow' };
    case 'prompt.submit':
      return { text: e.text };
    case 'ui.render':
      return { type: 'engine', ref: e.requestId };
    case 'command.run':
      return { text: '' };
    default:
      return {};
  }
};

export function engine({ surface = 'terminal', cwd = '/work' } = {}) {
  const regs = [];
  const on = (pattern, a, b) => {
    const [matcher, hook] = typeof a === 'function' ? [undefined, a] : [a, b];
    const reg = { pattern, matcher, hook, handler: undefined };
    regs.push(reg);
    const registration = {
      catch(handler) {
        reg.handler = handler;
        return registration;
      },
    };
    return registration;
  };
  host.register(on, {});

  const calls = [];
  const values = new Map();
  const store = new Map();
  const rendered = new Map();
  let now = 0;
  const refKey = (ref) => `${ref.plugin}/${ref.key}/${ref.id ?? ''}`;
  const answers = {
    'state.get': (ref) => {
      const got = values.get(refKey(ref));
      return got ? { value: got.value, version: got.version } : { version: 0 };
    },
    'state.set': (ref, value, options) => {
      const got = values.get(refKey(ref)) || { version: 0 };
      if (options && options.ifVersion !== undefined && options.ifVersion !== got.version) {
        return { isSet: false, version: got.version };
      }
      values.set(refKey(ref), { value, version: got.version + 1 });
      return { isSet: true, version: got.version + 1 };
    },
    'store.get': (key) => (store.has(key) ? store.get(key) : undefined),
    'store.set': (key, value) => {
      store.set(key, value);
    },
    'store.delete': (key) => {
      store.delete(key);
    },
    'store.keys': () => [...store.keys()],
    'clock.now': () => now,
    'clock.sleep': (ms) => {
      now += ms;
    },
    'session.id': () => 'test-session',
    'session.cwd': () => cwd,
    'ui.open': () => ({ isPlaced: true }),
    'ui.panes': () => [],
    'tool.register': (spec) => ({ tool: `mcp__${host.name}__${spec.name}` }),
  };
  const call = (noun, method) => (...args) => {
    const op = `${noun}.${method}`;
    calls.push({ op, args });
    const answer = answers[op];
    return Promise.resolve(answer ? answer(...args) : undefined);
  };
  const nouns = {
    ui: ['open', 'close', 'panes', 'status', 'toast', 'log', 'invalidate'],
    state: ['get', 'set'],
    store: ['get', 'set', 'delete', 'keys'],
    clock: ['now', 'sleep'],
    tool: ['list', 'call', 'check', 'register'],
    command: ['list', 'register', 'run'],
    session: ['id', 'cwd', 'root', 'model', 'turns', 'messages', 'usage'],
    turn: ['abort'],
    prompt: ['submit'],
    model: ['complete'],
    agent: ['spawn', 'list'],
    fs: ['read', 'write', 'list', 'exists', 'remove'],
    process: ['run'],
    http: ['fetch'],
    settings: ['read'],
    env: ['get', 'set'],
  };
  const $ = { plugin: Object.freeze({ name: host.name, root: host.root }) };
  for (const [noun, methods] of Object.entries(nouns)) {
    const o = {};
    for (const m of methods) o[m] = call(noun, m);
    $[noun] = o;
  }
  $.ui.resolve = () => {
    const table = {};
    for (const name of ELEMENTS.concat(['Input', 'Select'])) {
      table[name] = element(name);
    }
    return Object.freeze(table);
  };
  $.clock.after = () => Object.freeze({ cancel() {} });
  $.clock.every = () => Object.freeze({ cancel() {} });
  for (const k of Object.keys($)) Object.freeze($[k]);
  Object.freeze($);

  const dispatch = async (event, e, core) => {
    const links = regs.filter((r) => patternMatches(r.pattern, event));
    const run = async (from, ev) => {
      let i = from;
      while (i < links.length && !matches(links[i].matcher, ev)) i++;
      if (i >= links.length) return core ? core(ev) : coreOf(event, ev);
      const reg = links[i];
      let called = false;
      const next = (x) => {
        if (x === undefined) return Promise.reject(new Error('next() needs the event'));
        called = true;
        return run(i + 1, x);
      };
      next.event = event;
      try {
        const out = await reg.hook($, freeze(structuredCopy(ev)), next);
        if (out === undefined) throw new Error(`${event} hook returned nothing`);
        return out;
      } catch (err) {
        if (!reg.handler) return run(i + 1, ev);
        const handlerNext = (x) => run(i + 1, x);
        handlerNext.called = called;
        handlerNext.error = { kind: 'throw', message: String(err && err.message) };
        return reg.handler($, freeze(structuredCopy(ev)), handlerNext);
      }
    };
    const out = await run(0, { surface, ...e });
    if (event === 'ui.render') rendered.set(`${e.component} ${e.requestId}`, out);
    return out;
  };
  const structuredCopy = (v) => (v === undefined ? v : JSON.parse(JSON.stringify(v)));

  return Object.freeze({
    dispatch,
    ui: Object.freeze({ rendered: (component, requestId) => rendered.get(`${component} ${requestId}`) }),
    state: Object.freeze({ get: (ref) => (values.get(refKey(ref)) || {}).value }),
    store,
    calls,
  });
}

host.run = async () => {
  const out = [];
  for (const t of tests) {
    try {
      await t.fn();
      out.push({ name: t.name, ok: true });
    } catch (err) {
      out.push({ name: t.name, ok: false, message: String((err && err.message) || err) });
    }
  }
  return JSON.stringify(out);
};

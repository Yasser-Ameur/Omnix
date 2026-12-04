// The runtime side of `import ... from 'claude-code'` (and its alias
// 'omnix'): the state library a mod reads and writes `$.state` through
// (docs/omnix.md 4.18). Every other name Claude Code's module exports is a
// type. Written for Omnix after Claude Code's documented mod contract.
const ATOM = Symbol.for('omnix.atom');
const DERIVED = Symbol.for('omnix.derived');

const refOf = (src) => {
  if (!src || typeof src.plugin !== 'string' || typeof src.key !== 'string') {
    throw new TypeError('a state reference is { plugin, key } with literal strings');
  }
  const ref = { plugin: src.plugin, key: src.key };
  if (src.id !== undefined) ref.id = src.id;
  return ref;
};

// A shaped atom keeps `{ shape, value }`, so a reload naming another shape
// reads the stored value as absent.
const unwrap = (src, stored) => {
  if (stored === undefined) return undefined;
  if (!src || src.shape === undefined) return stored;
  const ok = stored !== null && typeof stored === 'object' && stored.shape === src.shape;
  return ok ? stored.value : undefined;
};
const wrap = (src, value) =>
  src && src.shape !== undefined ? { shape: src.shape, value } : value;

export function atom(ref, initial, options) {
  const out = { ...refOf(ref), initial, [ATOM]: true };
  if (options && options.shape !== undefined) out.shape = options.shape;
  return Object.freeze(out);
}

export function memberOf(family, e) {
  if (!e || e.requestId === undefined) throw new TypeError('memberOf needs an event with a requestId');
  return Object.freeze({ ...family, id: e.requestId });
}

export async function read($, src) {
  if (src && src[DERIVED]) return src.compute($);
  const got = await $.state.get(refOf(src));
  const value = unwrap(src, got.value);
  return value === undefined && src && src[ATOM] ? src.initial : value;
}

export async function update($, src, fn) {
  for (let attempt = 0; attempt < 32; attempt++) {
    const got = await $.state.get(refOf(src));
    let current = unwrap(src, got.value);
    if (current === undefined && src && src[ATOM]) current = src.initial;
    const next = fn(current);
    const done = await $.state.set(refOf(src), wrap(src, next), { ifVersion: got.version });
    if (done.isSet) return next;
  }
  throw new Error(`update(${src.plugin}/${src.key}): the value kept changing`);
}

export function derive(sources, fn) {
  let cache = null;
  return Object.freeze({
    [DERIVED]: true,
    async compute($) {
      const got = await Promise.all(
        sources.map(async (s) => {
          if (s && s[DERIVED]) return { value: await s.compute($), version: null };
          const g = await $.state.get(refOf(s));
          const v = unwrap(s, g.value);
          return { value: v === undefined && s[ATOM] ? s.initial : v, version: g.version };
        }),
      );
      const versions = got.map((g) => g.version);
      const cached =
        cache !== null &&
        versions.every((v, i) => v !== null && v === cache.versions[i]);
      if (cached) return cache.value;
      const value = fn(...got.map((g) => g.value));
      cache = { versions, value };
      return value;
    },
  });
}

// See the test in `classes.rs`. The value of this script is `[next, ran]`.
let seed = 7;
const below = (end) => {
  seed = (Math.imul(seed, 1103515245) + 12345) & 0x7fffffff;
  return (seed >> 8) % end;
};
const pick = (all) => all[below(all.length)];
let calls = 0;
const runs = () => ++calls;

// V8's own, no code of a program.
const ofStack = Object.getOwnPropertyDescriptor(new Error(), "stack").get;

const names = ["a", "b", "id", "name", "price", "__proto__", "constructor", "toString", "", "é", "я", "\ud800", "01", "-1", "n".repeat(70)];
const plain = [
  () => below(100),
  () => -below(100),
  () => below(100) / 7,
  () => -0,
  () => NaN,
  () => undefined,
  () => null,
  () => true,
  () => "text " + below(100),
  () => "я" + below(100),
  () => "é",
  () => 2 ** 40,
  () => 5n,
  () => new Date(below(1000)),
  () => new Uint8Array(below(5)),
  () => [below(9), "x"],
  () => ({}),
  () => ({ a: 1, b: { a: 2, b: 3 } }),
];
const define = (it, key, property) => Object.defineProperty(it, key, { configurable: true, enumerable: true, ...property });
class Stamps extends (function (it) { return it; }) {
  #mark = 1;
}
class Own {
  a = 1;
}
// These cross. After most of them the object is of another class than its neighbours.
const odd = [
  (it) => (it[below(4)] = 1),
  (it) => (it[4294967294] = 1),
  (it) => (it[4294967295] = 1),
  (it, key) => delete it[key],
  (it, key) => { delete it[key]; it[key] = 1; },
  (it, key) => define(it, key, { value: 2, writable: false }),
  (it, key) => define(it, key, { value: undefined }),
  (it) => Object.freeze(it),
  (it) => Object.seal(it),
  (it) => Object.preventExtensions(it),
  (it) => Object.setPrototypeOf(it, null),
  (it) => Object.setPrototypeOf(it, Object.setPrototypeOf(it, null) && Object.prototype),
  (it) => { for (let i = 0; i < 130; i++) it["n" + i] = i; },
  (it) => { for (let i = 0; i < 1100; i++) it["n" + i] = i; },
  (it) => { it[0] = 1; delete it[0]; },
  (it) => new Stamps(it),
  (it) => (it["long".repeat(300)] = 1),
];
// These are refused.
const refused = [
  (it, key) => define(it, key, { get: runs }),
  (it, key) => define(it, key, { set: runs }),
  (it, key) => define(it, key, { get: Math.random }),
  (it, key) => define(it, key, { value: 1, enumerable: false }),
  (it) => (it[Symbol()] = 1),
  (it) => define(it, 0, { get: runs }),
  (it) => Error.captureStackTrace(it),
  (it) => { Error.captureStackTrace(it); define(it, "stack", {}); },
  (it, key) => { Error.captureStackTrace(it); delete it.stack; define(it, key, { get: ofStack }); },
  (it, key) => { it[key] = [1, 2]; Error.captureStackTrace(it[key]); define(it[key], 1, { get: ofStack }); },
  (it) => Object.setPrototypeOf(it, {}),
  (it, key) => (it[key] = runs),
  (it, key) => (it[key] = Symbol()),
  (it, key) => (it[key] = [, 1]),
  (it, key) => (it[key] = it),
  (it, key) => (it[key] = new Proxy({}, { get: runs, ownKeys: runs, getPrototypeOf: runs })),
  (it, key) => (it[key] = new Own()),
  (it, key) => (it["x".repeat(20000)] = 1),
];
// Content that is not in the names, with the prototype of a plain object.
const others = [
  () => new Map([[1, 2]]),
  () => new Set(),
  () => [1, 2],
  () => new Date(0),
  () => /x/,
  () => new Number(1),
  () => new String("ab"),
  () => new Uint8Array(3),
  () => new ArrayBuffer(8),
  () => new Error("x"),
  () => Promise.resolve(),
  () => (function () { return arguments; })(1, 2),
  () => (function* () {})(),
  () => new WeakMap(),
  () => runs.bind(),
  () => new Own(),
].map((make) => () => Object.setPrototypeOf(make(), Object.prototype));

const ways = [
  (entries) => {
    const it = {};
    for (const [key, value] of entries) define(it, key, { value, writable: true });
    return it;
  },
  (entries) => Object.fromEntries(entries),
  (entries) => ({ ...Object.fromEntries(entries) }),
  (entries) => Object.assign(Object.create(Object.prototype), Object.fromEntries(entries)),
  (entries) => {
    const it = new (function () {})();
    Object.setPrototypeOf(it, Object.prototype);
    for (const [key, value] of entries) define(it, key, { value, writable: true });
    return it;
  },
  (entries) => JSON.parse(`{${entries.map(([key]) => `${JSON.stringify(key)}:${below(50)}`)}}`),
];
const change = (all, it) => {
  if (Object(it) !== it) return;
  // Of the global object no name that this script needs itself.
  const keys = it === globalThis ? [] : Reflect.ownKeys(it).filter((key) => typeof key === "string");
  try {
    pick(all)(it, keys.length ? pick(keys) : "a");
  } catch {
    // It was frozen, or has a getter there.
  }
};

// Objects made alike, each inside the next. The innermost is read when none of the others has been read to its end.
const chain = () => {
  const spoil = pick(pick([odd, refused]));
  // Of many names: only the first getter or setter under a name leads to a class that objects share.
  const key = pick(["last" + below(30), "last" + below(30), "inner"]);
  let it = null;
  for (let i = 4 + below(9); i > 0; i--) {
    it = { a: 1, inner: it };
    if (below(20) > 0) spoil(it, key);
  }
  return it;
};

const kept = [];
const next = () => {
  if (below(4) === 0) {
    const it = chain();
    calls = 0;
    return it;
  }
  for (let i = below(4); i > 0 && kept.length > 0; i--) change(pick([odd, refused]), pick(pick(kept)));
  const kinds = Array.from({ length: 1 + below(3) }, () => {
    const keys = [...new Set(Array.from({ length: below(7) }, () => (below(3) ? pick(names) : "k" + below(9))))];
    // Mostly one kind of value under one name, as in ordinary data.
    const values = keys.map(() => pick(plain));
    const way = pick(ways);
    return () => way(keys.map((key, i) => [key, (below(8) ? values[i] : pick(plain))()]));
  });
  const isQuiet = below(2) === 0;
  const list = Array.from({ length: 1 + below(30) }, () => {
    const it = pick(kinds)();
    if (below(6) === 0) change(odd, it);
    if (!isQuiet && below(20) === 0) change(refused, it);
    return !isQuiet && below(60) === 0 ? pick(others)() : it;
  });
  // The same object again, and one inside others.
  if (below(3) === 0) list.push(list[0], pick(list), { a: list[0], b: { a: pick(list), b: 1 } });
  if (below(50) === 0) list.push(globalThis);
  if (kept.length > 5) kept.shift();
  // Of some, what is read next has the same objects in it, changed meanwhile.
  if (kept.length > 0 && below(4) === 0) list.push(...pick(kept).slice(0, 5));
  kept.push(list);
  // Our own writes run setters. From here on nobody may.
  calls = 0;
  return below(5) === 0 ? { all: list, list } : list;
};
[next, () => calls];

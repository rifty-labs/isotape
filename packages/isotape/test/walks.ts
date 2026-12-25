const iterators = [[].values(), new Map().values(), new Set().values()].map((one) => Object.getPrototypeOf(one) as object);
const searches = ["indexOf", "includes", "find", "findIndex", "filter", "map", "some", "every", "forEach", "shift", "unshift", "splice"];

type Method = (this: unknown, ...all: unknown[]) => unknown;

/**
 * How many things the service goes over in `during`: each step of a loop over an array, a map or a set, and all of an array
 * that is searched or moved. This stands for the time of that, which no test can measure.
 * It does not see what V8 goes over itself: the gaps that deleted keys leave in a map or a set.
 */
export function countWalks(during: () => void): number {
  let steps = 0;
  const undo: (() => void)[] = [];
  /** Not `t.mock`: that takes no array, and `Array.prototype` is one. */
  const count = (prototype: object, name: string, size: (one: unknown) => number) => {
    const before = Object.getOwnPropertyDescriptor(prototype, name)!;
    const own = before.value as Method;
    const value: Method = function (...all) {
      steps += size(this);
      return Reflect.apply(own, this, all);
    };
    Object.defineProperty(prototype, name, { ...before, value });
    undo.push(() => Object.defineProperty(prototype, name, before));
  };
  for (const prototype of iterators) count(prototype, "next", () => 1);
  for (const name of searches) count(Array.prototype, name, (one) => (one as unknown[]).length);
  try {
    during();
  } finally {
    for (let i = 0; i < undo.length; i++) undo[i]!();
  }
  return steps;
}

import crypto from "node:crypto";
import { syncBuiltinESMExports } from "node:module";
import type { TestContext } from "node:test";
import { numberOf } from "../src/tenant-number.ts";

/** Two tenants whose names make the same number. Among some 100 000 there are two. */
export function sameNumber(): [string, string] {
  const names = new Map<number, string>();
  for (let i = 0; ; i++) {
    const name = `tenant ${i}`;
    const other = names.get(numberOf(name));
    if (other !== undefined) return [name, other];
    names.set(numberOf(name), name);
  }
}

/** From now on the hash of these names begins with these numbers. To find three like that takes a billion names. */
export function numbersAre(t: TestContext, numbers: Readonly<Record<string, number>>): void {
  const { createHash } = crypto;
  crypto.createHash = (...args) => {
    const hash = createHash(...args);
    const { update, digest } = hash;
    let last: unknown;
    hash.update = (data: unknown, ...rest: unknown[]) => ((last = data), Reflect.apply(update, hash, [data, ...rest]));
    hash.digest = (...rest: unknown[]) => {
      const bytes = Reflect.apply(digest, hash, rest);
      if (typeof last === "string" && Object.hasOwn(numbers, last)) bytes.writeUInt32LE(numbers[last]);
      return bytes;
    };
    return hash;
  };
  syncBuiltinESMExports();
  t.after(() => {
    crypto.createHash = createHash;
    syncBuiltinESMExports();
  });
}

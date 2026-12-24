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

import assert from "node:assert/strict";
import { test } from "node:test";
import { Line } from "../src/line.ts";
import { cases } from "./protocol/random.ts";

test("whatever comes, moves and leaves: the first is the one with the lowest order", () => {
  const { count, random } = cases(20_000);
  const line = new Line<number>();
  const orders = new Map<number, number>();
  for (let i = 0; i < count; i++) {
    const item = random.below(60);
    if (random.below(5) < 3) {
      // An order of its own for each, as runs have.
      const order = random.below(1000) * 60 + item;
      line.set(item, order);
      orders.set(item, order);
    } else {
      line.delete(item);
      orders.delete(item);
    }
    const [lowest] = [...orders].sort(([, a], [, b]) => a - b);
    assert.equal(line.first, lowest?.[0]);
    assert.equal(line.size, orders.size);
    if (i % 20 === 0) assert.deepEqual([...line], [...orders].sort(([, a], [, b]) => a - b).map(([item]) => item));
  }
});

import assert from "node:assert/strict";
import { test } from "node:test";
import { Line } from "../src/line.ts";
import { cases } from "./protocol/random.ts";

test("a line is in order, whoever comes, comes back or leaves", () => {
  const { count, random } = cases(20_000);
  const line = new Line<{ order: number }>();
  let expected: { order: number }[] = [];
  let order = 0;
  for (let i = 0; i < count; i++) {
    const step = random.below(4);
    if (step < 2 || expected.length === 0) {
      const waiter = { order: order++ };
      line.add(waiter);
      expected.push(waiter);
    } else {
      const waiter = step === 2 ? line.first! : random.pick(expected);
      assert.equal(line.delete(waiter), true);
      assert.equal(line.delete(waiter), false);
      expected = expected.filter((other) => other !== waiter);
      if (random.below(2) === 0) {
        line.add(waiter);
        expected.push(waiter);
        expected.sort((a, b) => a.order - b.order);
      }
    }
    assert.equal(line.first, expected[0]);
  }
  for (const waiter of expected) {
    assert.equal(line.first, waiter);
    line.delete(waiter);
  }
  assert.equal(line.first, undefined);
});

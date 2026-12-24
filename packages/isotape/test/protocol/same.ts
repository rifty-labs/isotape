import assert from "node:assert/strict";
import { types } from "node:util";

function isInvalidDate(value: unknown): value is Date {
  return types.isDate(value) && Object.getPrototypeOf(value) === Date.prototype && Number.isNaN(value.getTime());
}

/** Where both have an invalid date, `expected` gets that of `actual`. */
function shareInvalidDates(actual: object, expected: object): void {
  if (ArrayBuffer.isView(expected)) return;
  for (const key of Object.keys(expected)) {
    const [left, right] = [actual, expected].map((side) => Object.getOwnPropertyDescriptor(side, key)?.value as unknown);
    if (isInvalidDate(left) && isInvalidDate(right)) Object.defineProperty(expected, key, { value: left });
    else if (left instanceof Object && right instanceof Object) shareInvalidDates(left, right);
  }
}

/** `deepEqual`, for which two invalid dates differ in Node 24.14.1, but not in 24.16.0. */
export function assertSame(actual: unknown, expected: unknown): void {
  const sides = [{ value: actual }, { value: expected }] as const;
  shareInvalidDates(...sides);
  assert.deepEqual(...sides);
}

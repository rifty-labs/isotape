/**
 * What property names cost in V8, all of it: a value full of ill-chosen names must not take more time or
 * memory than its size says. Nowhere else is a name judged.
 */

/** V8 hashes a longer string by its length alone; docs/protocol.md, "Long keys". */
export const MAX_KEY_UNITS = 16_383;

/**
 * What a name takes, by the charges of docs/protocol.md, or undefined if it does not cross. The writer and
 * the reader both ask here.
 *
 * V8 hashes a name of more than 16,383 units by its length alone and compares it with every other of that
 * length, also those of earlier messages: no charge on one message bounds that.
 */
export function nameCharge(units: number, wide: boolean): number | undefined {
  return units <= MAX_KEY_UNITS ? 128 + (wide ? units * 2 : units) : undefined;
}

export const HIGHEST_INDEX = 2 ** 32 - 2;

/**
 * Whether V8 takes `name` for an array index: "7", but not "07", "7.5" or "7a". It makes room for all
 * indexes below one, 12 KiB for a lone "1000", unless the object keeps a table for them. For other names
 * the table would cost more than their charge.
 */
export function isIndex(name: string): boolean {
  const first = name.charCodeAt(0);
  if (!(first >= 0x30 && first <= 0x39)) return false;
  // `>>> 0` gives a whole number of 32 bits, whatever `name` is.
  const index = Number(name) >>> 0;
  return index <= HIGHEST_INDEX && String(index) === name;
}

/**
 * The most `valueBytes` may be. Past 2^23 names in one object V8 is far slower for each further one; by the
 * charge of a name and its value no value of this size has so many.
 */
export const MAX_VALUE_BYTES = 2 ** 30;

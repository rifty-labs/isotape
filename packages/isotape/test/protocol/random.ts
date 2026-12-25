/** Mulberry32: the same numbers for the same seed, on every machine. */
export class Random {
  #state: number;

  constructor(seed: number) {
    this.#state = seed;
  }

  /** From 0 to `end` - 1. */
  below(end: number): number {
    this.#state = (this.#state + 0x6d2b79f5) | 0;
    let t = Math.imul(this.#state ^ (this.#state >>> 15), 1 | this.#state);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return Math.floor((((t ^ (t >>> 14)) >>> 0) / 2 ** 32) * end);
  }

  pick<T>(from: readonly T[]): T {
    return from[this.below(from.length)]!;
  }

  text(): string {
    const length = this.pick([0, 1, 2, 5, 23, 24, 25, 63, 64, 200]);
    const highest = this.pick([0x7f, 0xff, 0x100, 0xffff]);
    return String.fromCharCode(...Array.from({ length }, () => this.below(highest + 1)));
  }

  #key(): string {
    return this.pick([
      () => this.pick(["__proto__", "constructor", "toString", "0", "7", "01", "", "a"]),
      () => this.text(),
      () => this.pick(["id", "name", "total"]),
    ])();
  }

  /** Any value that crosses. */
  value(depth: number): unknown {
    switch (this.below(depth === 0 ? 9 : 12)) {
      case 0:
        return undefined;
      case 1:
        return null;
      case 2:
        return this.below(2) === 0;
      case 3:
        return this.pick([0, -0, NaN, Infinity, -Infinity, 5e-324, -1, 0.1, 2 ** 31 - 1, 2 ** 31, -(2 ** 31), 2 ** 53]);
      case 4:
        return this.below(2 ** 32) * 10 ** (this.below(40) - 20);
      case 5:
        return this.pick([1n, -1n]) * BigInt(this.below(2 ** 32)) ** BigInt(this.below(6));
      case 6:
        return this.text();
      case 7:
        return new Date(this.pick([0, NaN, 8.64e15, -8.64e15, 1.7e12]));
      case 8:
        return Uint8Array.from({ length: this.below(100) }, () => this.below(256));
      case 9:
        return Array.from({ length: this.below(6) }, () => this.value(depth - 1));
      default: {
        const entries = Array.from({ length: this.below(6) }, () => [this.#key(), this.value(depth - 1)] as const);
        return Object.fromEntries(entries);
      }
    }
  }

  /** `bytes`, damaged in one to four places. */
  mutate(bytes: Buffer): Buffer {
    for (let times = 1 + this.below(4); times > 0; times--) {
      const at = this.below(bytes.length + 1);
      const insert = (...run: number[]) =>
        Buffer.concat([bytes.subarray(0, at), Buffer.from(run), bytes.subarray(at)]);
      bytes = this.pick([
        () => bytes.subarray(0, at),
        () => insert(this.below(15)),
        () => insert(0xff, 0xff, 0xff, 0xff, this.pick([0x0f, 0x10])),
        () => insert(this.pick([10, 11]), 0xff, 0x7f),
        () => Buffer.concat([bytes.subarray(0, at), bytes.subarray(at + 1)]),
        () => bytes.map((byte, i) => (i === at ? this.below(256) : byte)) as Buffer,
      ])();
    }
    return bytes;
  }
}

const bytes = Uint8Array.from({ length: (1 << 20) + 251 }, (_, i) => i % 251);

/** So many bytes, up to 1 MiB, that show when some are missing, doubled or in another place. */
export function pattern(length: number): Uint8Array<ArrayBuffer> {
  return bytes.subarray(0, length);
}

/** The same, and other bytes for each of 251 runs in a row. `token` ends with the number of the run. */
export function patternOf(token: string, length: number): Uint8Array<ArrayBuffer> {
  const first = Number(/\d+$/.exec(token)) % 251;
  return bytes.subarray(first, first + length);
}

/** The time limit of a randomized test: longer for a long run. */
export function limit(ms: number): { readonly timeout: number } {
  return { timeout: ms * Number(process.env.ISOTAPE_TIMES ?? 1) };
}

/** How many cases a randomized test does and from which seed; docs/protocol.md has the long run. */
export function cases(fixed: number): { count: number; random: Random } {
  const { ISOTAPE_TIMES, ISOTAPE_SEED } = process.env;
  return { count: fixed * Number(ISOTAPE_TIMES ?? 1), random: new Random(Number(ISOTAPE_SEED ?? 1)) };
}

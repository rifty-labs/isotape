import type { Buffer } from "node:buffer";
import { ValueError } from "./errors.ts";
import { Tag } from "./value.ts";
import { ALIGNMENT, byteLength, compose, HEADER_BYTES, type Long, MAX_BODY, TOO_LARGE, type Writer } from "./wire.ts";

const NONE: readonly Long[] = [];

/**
 * A message with its long bytes beside it. They go to the worker by its file, and the message names the places, or in
 * the message itself. Until one of `named` and `whole` is called these are still the arrays of the caller, who may change
 * them: so call one before anybody else runs.
 */
export class Loose {
  /** With `HEADER_BYTES` of room in front, as all messages here. */
  readonly #message: Buffer;
  /** In the order of `named`. Empty for nearly all messages. */
  readonly long: readonly Long[];
  readonly #lengthWhole: number;
  #whole: Buffer | undefined;

  constructor(message: Buffer, long: readonly Long[]) {
    this.#message = message;
    this.long = long;
    let length = message.length - HEADER_BYTES;
    for (const one of long) length += headLength(one) + one.length - (one.end - one.start);
    // Wherever the bytes go: what crosses must not depend on that.
    if (length > MAX_BODY) throw new ValueError("", TOO_LARGE);
    this.#lengthWhole = length;
  }

  /** The message for a worker that finds the long bytes at `places` in its file. Only that has them after this. */
  named(places: readonly number[]): Buffer {
    this.long.forEach((long, i) => {
      this.#message.writeUInt32LE(places[i]!, HEADER_BYTES + long.start + 1);
      long.bytes = undefined;
    });
    this.#whole = undefined;
    return this.#message;
  }

  /** The message with everything in it. Copies the long bytes, the first time. */
  whole(): Buffer {
    return this.long.length === 0 ? this.#message : (this.#whole ??= this.#join());
  }

  #join(): Buffer {
    const message = this.#message.subarray(HEADER_BYTES);
    const whole = compose((writer) => {
      writer.makeRoom(this.#lengthWhole);
      let done = 0;
      for (const long of this.long) {
        writer.raw(message.subarray(done, long.start));
        writer.u8(Tag.bytes);
        writer.content(bytesOf(long));
        done = long.end;
      }
      writer.raw(message.subarray(done));
    });
    // The arrays of the caller are not needed any more.
    let moved = HEADER_BYTES;
    for (const long of this.long) {
      const start = moved + long.start + headLength(long);
      long.bytes = whole.subarray(start, start + long.length);
      moved = start + long.length - long.end;
    }
    return whole;
  }
}

/** How much stands before the content where that is in the message. The offset has the same remainder there. */
function headLength({ start, length }: Long): number {
  const head = 1 + Math.ceil(Math.log2(length + 1) / 7);
  return head + ((ALIGNMENT - ((start + head) % ALIGNMENT)) % ALIGNMENT);
}

/** The content. Throws if the array is not what it was when the message was written. */
export function bytesOf({ bytes, length, path }: Long): Uint8Array {
  if (bytes === undefined) throw new Error("Long bytes are looked for here, and only the file of a worker has them");
  if (byteLength(bytes) !== length) {
    throw new ValueError(path, "has no bytes any more: its buffer was transferred or made smaller while the value was read.");
  }
  return bytes;
}

/** Writes a message, with long bytes beside it. */
export function composeLoose(write: (writer: Writer) => void): Loose {
  let long: Long[] | undefined;
  const message = compose((writer) => {
    writer.apart = (one) => void (long ??= []).push(one);
    write(writer);
  });
  return new Loose(message, long ?? NONE);
}

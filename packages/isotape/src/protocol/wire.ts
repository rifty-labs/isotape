import { Buffer } from "node:buffer";
import { ProtocolError } from "./errors.ts";
import { nameCharge } from "./names.ts";

/** Before each message the writer keeps room for the header of its first frame. */
export const HEADER_BYTES = 12;
/** The longest string V8 can make, in UTF-16 units. */
export const MAX_STRING_UNITS = 2 ** 29 - 24;
export const MAX_U32 = 0xffff_ffff;

/**
 * The largest body, in MiB and in bytes. A worker keeps one in one piece of memory, and V8's allocator, which it
 * uses for that, ends the process when asked for about 2 GiB at once.
 */
export const MAX_BODY_MIB = 2032;
export const MAX_BODY = MAX_BODY_MIB * 1024 * 1024;

/** What is said of a value or a message that is too large. */
export const TOO_LARGE = `is larger than ${MAX_BODY_MIB} MiB.`;

/**
 * A `Uint8Array` of this many bytes or more has its content at a multiple of `ALIGNMENT` in the message: where an
 * `ArrayBuffer` can lie without a copy. One that fits into a frame is quickly copied, and is not padded.
 */
export const ALIGNED_FROM = 64 * 1024;
export const ALIGNMENT = 8;

const SLAB_BYTES = 64 * 1024;
const NOTHING = Buffer.alloc(0);
const NOT_LATIN1 = /[^\x00-\xff]/;
/** Below this length a loop in JavaScript is faster than a call into Node. */
const SHORT = 24;

const lengthOf = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(Uint8Array.prototype), "length")!
  .get as (this: Uint8Array) => number;

/** Not `bytes.length`: an own property of that name would send what the buffer held before. */
export function byteLength(bytes: Uint8Array): number {
  return lengthOf.call(bytes);
}

const { get: bufferOf } = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(Uint8Array.prototype), "buffer")!;
const { get: offsetOf } = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(Uint8Array.prototype), "byteOffset")!;

/** The same bytes, in an array that has nothing of the caller's on it. It has none any more if the buffer loses them. */
export function plainView(bytes: Uint8Array): Uint8Array {
  return new Uint8Array(bufferOf!.call(bytes), offsetOf!.call(bytes), byteLength(bytes));
}

/** The content of a long `Uint8Array` that does not stand in the message, or not yet. */
export interface Long {
  /** What the message has in its stead: from here to there it says where the content is. */
  readonly start: number;
  readonly end: number;
  readonly length: number;
  /** Where in the value the array is, for people. */
  readonly path: string;
  /** Undefined while only the worker's file has it. */
  bytes: Uint8Array | undefined;
}

/**
 * Writes messages one after another into shared slabs, so that a small message costs one view and
 * no allocation of its own. A large one gets a buffer that the writer does not keep. Bytes given out are
 * never written again.
 */
export class Writer {
  #buffer = Buffer.allocUnsafeSlow(SLAB_BYTES);
  #words: DataView | undefined;
  #start = 0;
  #position = 0;
  /** Takes the long bytes of the message, which are not written into it then. */
  apart: ((long: Long) => void) | undefined;

  /** Starts a message. One that was started and not finished is dropped. */
  begin(): void {
    this.drop();
    this.#reserve(HEADER_BYTES);
    this.#position += HEADER_BYTES;
  }

  /** Forgets the message that was started. */
  drop(): void {
    this.#dropLarge();
    this.#position = this.#start;
  }

  /** The message, with `HEADER_BYTES` of room in front. */
  finish(): Buffer {
    const message = this.#buffer.subarray(this.#start, this.#position);
    this.#start = this.#position;
    this.#dropLarge();
    return message;
  }

  #dropLarge(): void {
    if (this.#buffer.length <= SLAB_BYTES) return;
    this.#buffer = NOTHING;
    this.#words = undefined;
    this.#start = 0;
  }

  /** Bytes in this message so far. */
  get length(): number {
    return this.#position - this.#start - HEADER_BYTES;
  }

  #reserve(bytes: number): void {
    const needed = this.#position + bytes;
    if (needed > this.#buffer.length) this.#grow(needed - this.#start);
  }

  #grow(needed: number): void {
    const written = this.#position - this.#start;
    // Twice the room there was: then all copies of a message together are less than twice its length.
    const size = needed <= SLAB_BYTES ? SLAB_BYTES : Math.max(needed, this.#buffer.length * 2);
    const next = Buffer.allocUnsafeSlow(size);
    this.#buffer.copy(next, 0, this.#start, this.#position);
    this.#buffer = next;
    this.#words = undefined;
    this.#start = 0;
    this.#position = written;
  }

  u8(value: number): void {
    this.#reserve(1);
    this.#buffer[this.#position++] = value;
  }

  /** A whole number from 0 to 2^32-1, 7 bits a byte, lowest first. */
  varint(value: number): void {
    this.#reserve(5);
    while (value > 0x7f) {
      this.#buffer[this.#position++] = (value & 0x7f) | 0x80;
      value >>>= 7;
    }
    this.#buffer[this.#position++] = value;
  }

  u64(value: bigint): void {
    this.#reserve(8);
    this.#words ??= new DataView(this.#buffer.buffer, this.#buffer.byteOffset, this.#buffer.length);
    this.#words.setBigUint64(this.#position, value, true);
    this.#position += 8;
  }

  f64(value: number): void {
    this.#reserve(8);
    this.#position = this.#buffer.writeDoubleLE(value, this.#position);
  }

  /** Zeros up to a multiple of `ALIGNMENT`, where a value written apart may be put: it began at offset 0. */
  align(): void {
    while (this.length % ALIGNMENT !== 0) this.u8(0);
  }

  /** The length and the content of a `Uint8Array`. */
  content(value: Uint8Array): void {
    this.varint(byteLength(value));
    if (byteLength(value) >= ALIGNED_FROM) this.align();
    this.raw(value);
  }

  /**
   * Room for a place in the worker's file, and the length of what is there. What follows is as if the content stood here,
   * so that it can still be put here without moving the rest off its even offsets.
   */
  place(length: number): void {
    for (const number of [0, length]) for (let shift = 0; shift < 32; shift += 8) this.u8((number >>> shift) & 0xff);
    while (this.length % ALIGNMENT !== length % ALIGNMENT) this.u8(0);
  }

  /** Before a message of a known length, so that it is not copied to grow. */
  makeRoom(bytes: number): void {
    this.#reserve(bytes);
  }

  /** Length and content. */
  bytes(value: Uint8Array): void {
    this.varint(byteLength(value));
    this.raw(value);
  }

  raw(value: Uint8Array): void {
    const length = byteLength(value);
    this.#reserve(length);
    this.#buffer.set(value, this.#position);
    this.#position += length;
  }

  string(value: string): void {
    const units = value.length;
    if (units < SHORT) {
      this.#reserve(1 + units);
      const buffer = this.#buffer;
      const start = this.#position + 1;
      let wide = false;
      for (let i = 0; i < units; i++) {
        const unit = value.charCodeAt(i);
        if (unit > 0xff) {
          wide = true;
          break;
        }
        buffer[start + i] = unit;
      }
      if (!wide) {
        buffer[start - 1] = units << 1;
        this.#position = start + units;
        return;
      }
    } else if (!NOT_LATIN1.test(value)) {
      this.varint(units * 2);
      this.#reserve(units);
      this.#position += this.#buffer.write(value, this.#position, "latin1");
      return;
    }
    this.varint(units * 2 + 1);
    this.#reserve(1 + units * 2);
    if (this.length % 2 === 1) this.#buffer[this.#position++] = 0;
    this.#position += this.#buffer.write(value, this.#position, "utf16le");
  }
}

let idle: Writer | undefined = new Writer();

/** Writes one message, with `HEADER_BYTES` of room in front. */
export function compose(write: (writer: Writer) => void): Buffer {
  // A value can run a getter of the service, and that can begin a message of its own.
  const writer = idle ?? new Writer();
  idle = undefined;
  writer.begin();
  try {
    write(writer);
    return writer.finish();
  } finally {
    // It holds the arrays of the caller, and the next message may not come for long.
    writer.apart = undefined;
    idle = writer;
  }
}

const KEYS = 512;
const keys: string[] = new Array<string>(KEYS).fill("");

/** The longest `Uint8Array` in a message, `ALIGNED_FROM` bytes or more: where its content begins in the body, and its length. */
export interface Longest {
  readonly at: number;
  readonly length: number;
}

/**
 * The content of the longest `Uint8Array`, taken out of the message while it arrived. In its place the message has
 * `gapOf(bytes.length)` bytes that mean nothing.
 */
export interface Apart {
  readonly at: number;
  /** In an `ArrayBuffer` of their own, of exactly their length. */
  readonly bytes: Uint8Array;
}

/** So many bytes in place of `length`: what comes after them stands as before to a multiple of `ALIGNMENT`. */
export function gapOf(length: number): number {
  return length % ALIGNMENT;
}

/** Reads one message. Each read checks that the bytes are there and throws `ProtocolError`. */
export class Reader {
  readonly buffer: Buffer;
  position = 0;
  #apart: Apart | undefined;
  /** What the message says of its longest `Uint8Array`, until that is read. */
  #longest: Longest | undefined;
  /** Gives the bytes at a place in the worker's file. Only for the tests, where one plays the worker. */
  file: ((at: number, length: number) => Uint8Array) | undefined;
  /** What the value being read has taken, by the charges of docs/protocol.md, and may take. */
  size = 0;
  most = Infinity;
  /**
   * The least number of bytes the arrays and objects around this point still need. A count is
   * accepted only when it fits beside them, so all counts of a message together never pass its
   * length.
   */
  #owed = 0;

  constructor(buffer: Buffer, apart?: Apart) {
    this.buffer = buffer;
    this.#apart = apart;
  }

  /** Moves past `bytes` bytes and returns where they start. */
  take(bytes: number): number {
    const start = this.position;
    if (bytes > this.buffer.length - start) throw new ProtocolError("truncated");
    this.position = start + bytes;
    return start;
  }

  /** Called before anything of this size is made. */
  charge(size: number): void {
    this.size += size;
    if (this.size > this.most) throw new ProtocolError("too-large");
  }

  /** A count of things of at least `least` bytes each. `paid` takes each off again. */
  count(least: number): number {
    const count = this.varint();
    const owed = this.#owed + count * least;
    if (owed > this.buffer.length - this.position) throw new ProtocolError("truncated");
    this.#owed = owed;
    return count;
  }

  paid(least: number): void {
    this.#owed -= least;
  }

  u8(): number {
    return this.buffer[this.take(1)]!;
  }

  varint(): number {
    let byte = this.u8();
    if (byte < 0x80) return byte;
    let value = byte & 0x7f;
    for (let scale = 0x80; scale < 2 ** 28; scale *= 0x80) {
      byte = this.u8();
      value += (byte & 0x7f) * scale;
      if (byte < 0x80) return value;
    }
    byte = this.u8();
    if (byte > 0x0f) throw new ProtocolError("bad-number");
    return value + byte * 2 ** 28;
  }

  f64(): number {
    const value = this.buffer.readDoubleLE(this.take(8));
    // One NaN, whatever its bits were: they would survive into what the service writes next.
    return Number.isNaN(value) ? NaN : value;
  }

  bytes(): Buffer {
    const length = this.varint();
    const start = this.take(length);
    return this.buffer.subarray(start, start + length);
  }

  /** What stands in front of a value that may hold a long `Uint8Array`: where the longest is, or zeros if there is none. */
  longest(): Longest | undefined {
    const at = this.buffer.readUInt32LE(this.take(4));
    const length = this.buffer.readUInt32LE(this.take(4));
    if (at === 0 && length === 0) return undefined;
    if (length < ALIGNED_FROM || at % ALIGNMENT !== 0 || at < this.position) throw new ProtocolError("bad-field");
    return { at, length };
  }

  /** Until `foundLongest` the value that is read must have it. */
  expectLongest(longest: Longest | undefined): void {
    this.#longest = longest;
  }

  /** Whether there is one where the message said, if it said so. */
  get foundLongest(): boolean {
    return this.#longest === undefined && this.#apart === undefined;
  }

  /** The content of a `Uint8Array`: as `bytes`, and padded if it is long. If it came apart, that is it, and else a part of the message. */
  content(): Uint8Array {
    const length = this.varint();
    if (length >= ALIGNED_FROM) {
      const end = Math.ceil(this.position / ALIGNMENT) * ALIGNMENT;
      for (let i = this.take(end - this.position); i < end; i++) {
        if (this.buffer[i] !== 0) throw new ProtocolError("bad-field");
      }
      if (this.#longest?.at === this.position && this.#longest.length === length) {
        const apart = this.#apart;
        this.#longest = undefined;
        this.#apart = undefined;
        if (apart !== undefined) {
          this.take(gapOf(length));
          return apart.bytes;
        }
      }
    }
    const start = this.take(length);
    return this.buffer.subarray(start, start + length);
  }

  /** Whether `content` gave a part of the message, which does not stay. */
  isPart(content: Uint8Array): boolean {
    return content.buffer === this.buffer.buffer;
  }

  /** Where the content of a `Uint8Array` lies in the worker's file. */
  place(): { readonly at: number; readonly length: number } {
    const at = this.buffer.readUInt32LE(this.take(4));
    const length = this.buffer.readUInt32LE(this.take(4));
    if (length < ALIGNED_FROM || at % ALIGNMENT !== 0) throw new ProtocolError("bad-field");
    while (this.position % ALIGNMENT !== length % ALIGNMENT) if (this.u8() !== 0) throw new ProtocolError("bad-field");
    return { at, length };
  }

  /** `overhead` is charged on top of the text. */
  string(overhead: number): string {
    const head = this.varint();
    const units = Math.floor(head / 2);
    if (units > MAX_STRING_UNITS) throw new ProtocolError("too-long");
    this.charge(overhead + (head % 2 === 0 ? units : units * 2));
    return this.#text(head);
  }

  #text(head: number): string {
    const units = Math.floor(head / 2);
    if (head % 2 === 0) {
      const start = this.take(units);
      return this.buffer.toString("latin1", start, start + units);
    }
    if (this.position % 2 === 1 && this.u8() !== 0) throw new ProtocolError("bad-field");
    const start = this.take(units * 2);
    return this.buffer.toString("utf16le", start, start + units * 2);
  }

  /**
   * A string that names a property. Objects of one shape repeat their names, so the last ones read
   * are kept and compared byte by byte, which is cheaper than asking V8 for the string again.
   */
  name(): string {
    const { buffer, position } = this;
    const head = position < buffer.length ? buffer[position]! : 1;
    const units = head >> 1;
    // Wide names, and those of 64 units and more, set one of the two bits.
    if ((head & 0x81) !== 0 || units === 0) return this.#newName();
    const slot = (buffer[position + 1]! * 31 + buffer[position + units]! * 7 + units) & (KEYS - 1);
    const known = keys[slot]!;
    if (known.length === units) {
      let i = 0;
      while (i < units && known.charCodeAt(i) === buffer[position + 1 + i]) i++;
      if (i === units) {
        this.charge(nameCharge(units, false)!);
        this.position = position + 1 + units;
        return known;
      }
    }
    return (keys[slot] = this.#newName());
  }

  #newName(): string {
    const head = this.varint();
    const charge = nameCharge(Math.floor(head / 2), head % 2 === 1);
    if (charge === undefined) throw new ProtocolError("too-long");
    this.charge(charge);
    return this.#text(head);
  }

  end(): void {
    if (this.position !== this.buffer.length) throw new ProtocolError("trailing-bytes");
  }
}

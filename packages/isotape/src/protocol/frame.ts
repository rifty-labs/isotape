import { Buffer } from "node:buffer";
import { ProtocolError, ValueError } from "./errors.ts";
import { type Apart, byteLength, gapOf, HEADER_BYTES, type Longest, MAX_BODY, TOO_LARGE } from "./wire.ts";

/** Where a longer message is cut, so that with its header a frame is 64 KiB. */
export const MAX_PAYLOAD = 64 * 1024 - HEADER_BYTES;

/** Pieces to write one after another, with nothing between them. */
export type Frame = readonly Uint8Array[];

function writeHeader(at: Buffer, kind: number, id: number, length: number, total: number): void {
  if (total > MAX_BODY) throw new ValueError("", TOO_LARGE);
  at.writeUInt16LE(kind, 0);
  at.writeUInt16LE(length, 2);
  at.writeUInt32LE(id, 4);
  at.writeUInt32LE(total, 8);
}

/**
 * Cuts a message of the `Writer`, which has room for a header in front. `tail` is the rest of the
 * body, if it was written apart. Copies nothing.
 */
export function cutMessage(kind: number, id: number, message: Buffer, tail?: Uint8Array): Frame[] {
  const body = message.length - HEADER_BYTES;
  const total = body + (tail?.length ?? 0);
  if (tail !== undefined && total <= MAX_PAYLOAD) {
    writeHeader(message, kind, id, total, total);
    return [[message, tail]];
  }
  const first = Math.min(body, MAX_PAYLOAD);
  writeHeader(message, kind, id, first, total);
  if (first === total) return [[message]];
  const end = HEADER_BYTES + first;
  const frames: Frame[] = [[message.subarray(0, end)]];
  if (end < message.length) frames.push(...cut(kind, id, message.subarray(end), total));
  if (tail !== undefined) frames.push(...cut(kind, id, tail, total));
  return frames;
}

/** Of the message that was cut into these. */
export function bodyLength(frames: readonly Frame[]): number {
  return (frames[0]![0] as Buffer).readUInt32LE(8);
}

/** Cuts a body without such room, such as shared bytes. Copies nothing. */
export function cutBody(kind: number, id: number, body: Uint8Array): Frame[] {
  return cut(kind, id, body, byteLength(body));
}

/** `rest` is what is left of the `total` bytes of the message. */
function cut(kind: number, id: number, rest: Uint8Array, total: number): Frame[] {
  const frames: Frame[] = [];
  const length = byteLength(rest);
  let start = 0;
  do {
    const payload = rest.subarray(start, start + MAX_PAYLOAD);
    const header = Buffer.allocUnsafe(HEADER_BYTES);
    writeHeader(header, kind, id, payload.length, total);
    frames.push([header, payload]);
    start += payload.length;
  } while (start < length);
  return frames;
}

/** A message that has begun to arrive. Room for all of it is made at its first bytes, and it is never moved. */
class Part {
  /** Bytes of the whole message, and those that have arrived. */
  readonly total: number;
  length = 0;
  bytes: Buffer | undefined;
  /** Its longest `Uint8Array`, which goes where it stays. */
  apart: Apart | undefined;

  constructor(total: number) {
    this.total = total;
  }

  /** `longest` finds the array in the first bytes. */
  add(piece: Buffer, longest: (first: Buffer) => Longest | undefined): void {
    if (piece.length === 0) return;
    this.bytes ??= this.#makeRoom(longest(piece));
    const start = this.length;
    this.length += piece.length;
    if (this.apart === undefined) {
      this.bytes.set(piece, start);
      return;
    }
    const { at, bytes } = this.apart;
    const end = at + bytes.length;
    // How much of the piece is before the array, and how much before its end.
    const before = Math.min(Math.max(at - start, 0), piece.length);
    const upTo = Math.min(Math.max(end - start, 0), piece.length);
    if (before > 0) this.bytes.set(piece.subarray(0, before), start);
    if (upTo > before) bytes.set(piece.subarray(before, upTo), start + before - at);
    if (piece.length > upTo) this.bytes.set(piece.subarray(upTo), start + upTo - bytes.length + gapOf(bytes.length));
  }

  #makeRoom(longest: Longest | undefined): Buffer {
    if (longest === undefined || longest.at + longest.length > this.total) return Buffer.allocUnsafeSlow(this.total);
    const { at, length } = longest;
    const { buffer } = Buffer.allocUnsafeSlow(length);
    this.apart = { at, bytes: new Uint8Array(buffer) };
    const gap = gapOf(length);
    return Buffer.allocUnsafeSlow(this.total - length + gap).fill(0, at, at + gap);
  }
}

/**
 * Puts messages together from whatever pieces the pipe gives. A message that arrives in one piece
 * is handed on as a view of that piece; any other is copied, once, into a buffer of its own, and its longest
 * `Uint8Array` into another one if `longest` finds that in the first piece.
 */
export class FrameReader {
  readonly #header = Buffer.alloc(HEADER_BYTES);
  #headerLength = 0;
  /** Payload of the current frame still to come; -1 between frames. */
  #left = -1;
  #kind = 0;
  #id = 0;
  /** Where the current frame goes. Undefined while it may still arrive in one piece. */
  #part: Part | undefined;
  /** Messages of several frames, by kind and id. */
  readonly #parts = new Map<number, Part>();
  readonly #longest: (kind: number, first: Buffer) => Longest | undefined;

  constructor(longest: (kind: number, first: Buffer) => Longest | undefined = () => undefined) {
    this.#longest = longest;
  }

  /**
   * `limit` gives the largest body a message may have, or throws if it may not come at all. It is
   * asked at each header, before room is made for anything. `isOver` is asked after each message of several pieces, the
   * only ones that can take much longer to read than the chunk they end in. If it says so, this gives back what is left
   * of the chunk, which has to come first at the next call.
   */
  receive(
    chunk: Buffer,
    limit: (kind: number, id: number) => number,
    deliver: (kind: number, id: number, body: Buffer, apart: Apart | undefined) => void,
    isOver: () => boolean = () => false,
  ): Buffer | undefined {
    let position = 0;
    for (;;) {
      if (this.#left < 0) {
        const missing = HEADER_BYTES - this.#headerLength;
        if (chunk.length - position < missing) {
          this.#headerLength += chunk.copy(this.#header, this.#headerLength, position);
          return undefined;
        }
        if (missing === HEADER_BYTES) this.#open(chunk, position, limit);
        else {
          chunk.copy(this.#header, this.#headerLength, position, position + missing);
          this.#open(this.#header, 0, limit);
        }
        this.#headerLength = 0;
        position += missing;
      }
      const piece = chunk.subarray(position, position + this.#left);
      position += piece.length;
      if (this.#part === undefined && piece.length === this.#left) {
        this.#left = -1;
        deliver(this.#kind, this.#id, piece, undefined);
        continue;
      }
      const part = (this.#part ??= new Part(this.#left));
      part.add(piece, (first) => this.#longest(this.#kind, first));
      this.#left -= piece.length;
      if (this.#left > 0) return undefined;
      this.#left = -1;
      this.#part = undefined;
      if (part.length === part.total) {
        // A frame that was a whole message is not in the map, but another of the same name may be.
        const name = key(this.#kind, this.#id);
        if (this.#parts.get(name) === part) this.#parts.delete(name);
        deliver(this.#kind, this.#id, part.bytes!, part.apart);
        if (position < chunk.length && isOver()) return chunk.subarray(position);
      }
    }
  }

  /** For the tests: messages that have begun to arrive in several frames, and the room made for them. */
  get partial(): { readonly kind: number; readonly id: number; readonly bytes: number }[] {
    return [...this.#parts].map(([name, { total }]) => {
      const id = name % 2 ** 32;
      return { kind: (name - id) / 2 ** 32, id, bytes: total };
    });
  }

  /** Whether a message of this kind and id has begun to arrive in several frames and not ended. */
  isPartial(kind: number, id: number): boolean {
    return this.#parts.has(key(kind, id));
  }

  #open(header: Buffer, at: number, limit: (kind: number, id: number) => number): void {
    const kind = header.readUInt16LE(at);
    const length = header.readUInt16LE(at + 2);
    const id = header.readUInt32LE(at + 4);
    const total = header.readUInt32LE(at + 8);
    if (total > limit(kind, id)) throw new ProtocolError("too-large");
    this.#kind = kind;
    this.#id = id;
    this.#left = length;
    if (length === total) return;
    const name = key(kind, id);
    let part = this.#parts.get(name);
    if (part === undefined) {
      if (length === 0 || length > total) throw new ProtocolError("bad-frame");
      part = new Part(total);
      this.#parts.set(name, part);
    } else if (length === 0 || total !== part.total || length > total - part.length) {
      throw new ProtocolError("bad-frame");
    }
    this.#part = part;
  }
}

function key(kind: number, id: number): number {
  return kind * 2 ** 32 + id;
}

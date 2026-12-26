import { Buffer } from "node:buffer";
import { types } from "node:util";
import { deserialize, Deserializer } from "node:v8";
import { ProtocolError, ValueError } from "./errors.ts";
import { HIGHEST_INDEX, isIndex, nameCharge } from "./names.ts";
import { ALIGNED_FROM, byteLength, type Longest, MAX_BODY, plainView, type Reader, TOO_LARGE, type Writer } from "./wire.ts";

const MAX_DEPTH = 100;
/** V8's own limit for a bigint: 2^30 bits. */
const MAX_BIGINT_WORDS = 2 ** 24;
const MAX_DATE = 8.64e15;

export const Tag = {
  undefined: 0,
  null: 1,
  false: 2,
  true: 3,
  int: 4,
  f64: 5,
  bigint: 6,
  string: 7,
  date: 8,
  bytes: 9,
  array: 10,
  object: 11,
  sharedBytes: 12,
  bytesInFile: 13,
  longInside: 14,
} as const;

/**
 * What a value takes in the service's memory, roughly and never much less: the unit of
 * `valueBytes`. Text and bytes count as they are on top of these; names are in names.ts. Each is at least
 * what the kind takes in the message, so that a message is never longer than its value is large.
 */
const Charge = { other: 40, object: 160, bytes: 256 } as const;

/** The id the worker knows these shared bytes by, or undefined if `value` is something else. */
export type SharedBytesId = (value: object) => number | undefined;

type Path = (string | number)[];

/**
 * Appends `value` to the message. Throws `ValueError` for anything outside the table "Values" in
 * docs/api.md. It runs no getter of the value but one at an index of an array: looking for those would be one more
 * question to V8 for each element. After an error the message is dropped.
 */
export function writeValue(writer: Writer, value: unknown, sharedBytesId: SharedBytesId): void {
  try {
    write(writer, value, sharedBytesId, []);
  } catch (error) {
    writer.drop();
    throw error;
  }
}

function write(writer: Writer, value: unknown, shared: SharedBytesId, path: Path): void {
  switch (typeof value) {
    case "undefined":
      return writer.u8(Tag.undefined);
    case "boolean":
      return writer.u8(value ? Tag.true : Tag.false);
    case "number":
      if ((value | 0) === value && !Object.is(value, -0)) {
        writer.u8(Tag.int);
        return writer.varint(((value << 1) ^ (value >> 31)) >>> 0);
      }
      writer.u8(Tag.f64);
      return writer.f64(value);
    case "string":
      writer.u8(Tag.string);
      return writer.string(value);
    case "bigint":
      return writeBigInt(writer, value);
    case "object":
      return value === null ? writer.u8(Tag.null) : writeObject(writer, value, shared, path);
    default:
      throw refused(path, `is a ${typeof value}`);
  }
}

function writeObject(writer: Writer, value: object, shared: SharedBytesId, path: Path): void {
  if (types.isProxy(value)) throw refused(path, "is a Proxy");
  const prototype: object | null = Object.getPrototypeOf(value);
  if (prototype === Object.prototype) return writeEntries(writer, value, shared, path);
  if (isPlain(prototype)) {
    // Its content is not in its properties: it would arrive as `{}`.
    if (isBuiltIn(value)) throw refused(path, `is ${describe(value)}`);
    return writeEntries(writer, value, shared, path);
  }
  if (Array.isArray(value)) {
    // The prototype of all arrays is an array itself, also in another realm, and has this property of its
    // own. One that inherits from it is some class of the service.
    if (prototype !== Array.prototype && !(Array.isArray(prototype) && Object.hasOwn(prototype, Symbol.unscopables))) {
      throw refused(path, `is ${describe(value)}`);
    }
    return writeElements(writer, value, shared, path);
  }
  if (types.isUint8Array(value)) {
    if (prototype !== Uint8Array.prototype && prototype !== Buffer.prototype && !isForeign(prototype!, "BYTES_PER_ELEMENT")) {
      throw refused(path, `is ${describe(value)}`);
    }
    const length = byteLength(value);
    if (length === 0 && isGone(value)) {
      throw new ValueError(show(path), "has no bytes any more: its buffer was transferred or made smaller.");
    }
    if (length > MAX_BODY) throw new ValueError(show(path), TOO_LARGE);
    if (writer.apart !== undefined && length >= ALIGNED_FROM) {
      const start = writer.length;
      writer.u8(Tag.bytesInFile);
      writer.place(length);
      return writer.apart({ start, end: writer.length, length, path: show(path), bytes: plainView(value) });
    }
    writer.u8(Tag.bytes);
    return writer.content(value);
  }
  if (types.isDate(value) && (prototype === Date.prototype || isForeign(prototype!, "getTime"))) {
    writer.u8(Tag.date);
    return writer.f64(Date.prototype.getTime.call(value));
  }
  const id = shared(value);
  if (id === undefined) throw refused(path, `is ${describe(value)}`);
  writer.u8(Tag.sharedBytes);
  writer.varint(id);
}

/** Also true for the `Object.prototype` of another realm, such as a `vm` context. */
export function isPlain(prototype: object | null): boolean {
  return prototype === Object.prototype || prototype === null || isRoot(prototype);
}

function isRoot(prototype: object): boolean {
  return Object.getPrototypeOf(prototype) === null && Object.hasOwn(prototype, "isPrototypeOf");
}

/**
 * Whether this is the prototype of `Date` or `Uint8Array` in another realm, by a property of it. A
 * subclass may have that property too, but stands further from the root.
 */
function isForeign(prototype: object, property: "getTime" | "BYTES_PER_ELEMENT"): boolean {
  if (!Object.hasOwn(prototype, property)) return false;
  let parent: object | null = Object.getPrototypeOf(prototype);
  if (parent !== null && property === "BYTES_PER_ELEMENT") parent = Object.getPrototypeOf(parent);
  return parent !== null && isRoot(parent);
}

function isBuiltIn(value: object): boolean {
  return (
    ArrayBuffer.isView(value) ||
    types.isDate(value) ||
    types.isMap(value) ||
    types.isSet(value) ||
    types.isPromise(value) ||
    types.isRegExp(value) ||
    types.isAnyArrayBuffer(value) ||
    types.isBoxedPrimitive(value)
  );
}

/** More objects whose content is not in their properties. Node has no such question for the rest. */
function isOpaque(value: object): boolean {
  return (
    types.isWeakMap(value) ||
    types.isWeakSet(value) ||
    types.isMapIterator(value) ||
    types.isSetIterator(value) ||
    types.isGeneratorObject(value) ||
    types.isNativeError(value) ||
    types.isExternal(value)
  );
}

/** Whether an array of length 0 has lost its bytes. Any method of its own tells, by throwing. */
export function isGone(bytes: Uint8Array): boolean {
  try {
    Uint8Array.prototype.indexOf.call(bytes, 0);
    return false;
  } catch {
    return true;
  }
}

function writeElements(writer: Writer, value: unknown[], shared: SharedBytesId, path: Path): void {
  const depth = path.length;
  if (depth === MAX_DEPTH) throw tooDeep(path);
  const count = value.length;
  writer.u8(Tag.array);
  writer.varint(count);
  for (let i = 0; i < count; i++) {
    path[depth] = i;
    const element = value[i];
    if (element === undefined) {
      const property = Object.getOwnPropertyDescriptor(value, i);
      if (property === undefined) {
        throw new ValueError(show(path), "is a hole in an array. Put a value there, or `undefined`.");
      }
      if (property.set !== undefined && property.get === undefined) throw accessor(path);
    }
    write(writer, element, shared, path);
  }
  path.length = depth;
}

function writeEntries(writer: Writer, value: object, shared: SharedBytesId, path: Path): void {
  const depth = path.length;
  if (depth === MAX_DEPTH) throw tooDeep(path);
  const keys = Object.getOwnPropertyNames(value);
  // A `Map` that was given the prototype of plain objects would arrive as `{}`. Asked only of an object
  // without properties: of every object, it would be 15 more questions to V8 on the hot path.
  if (keys.length === 0 && (isBuiltIn(value) || isOpaque(value))) throw refused(path, `is ${describe(value)}`);
  if (Object.getOwnPropertySymbols(value).length > 0) {
    throw new ValueError(show(path), "has a symbol as a key. Only string keys cross.");
  }
  writer.u8(Tag.object);
  writer.varint(keys.length);
  for (const key of keys) {
    if (nameCharge(key.length, false) === undefined) {
      path.length = depth;
      throw new ValueError(show(path), "has a key longer than 16,383 characters. Put long text in a value.");
    }
    path[depth] = key;
    // The descriptor, not `value[key]`: a getter must be refused, not run.
    const property = Object.getOwnPropertyDescriptor(value, key);
    if (property === undefined) {
      throw new ValueError(show(path), "went away while the value was read. A getter in an array did that.");
    }
    if (property.get !== undefined || property.set !== undefined) throw accessor(path);
    if (!property.enumerable) {
      throw new ValueError(show(path), "is not enumerable. Only ordinary properties cross.");
    }
    writer.string(key);
    write(writer, property.value, shared, path);
  }
  path.length = depth;
}

function writeBigInt(writer: Writer, value: bigint): void {
  writer.u8(Tag.bigint);
  if (value === 0n) return writer.u8(0);
  const negative = value < 0n;
  const magnitude = negative ? -value : value;
  if (magnitude <= 0xffff_ffff_ffff_ffffn) {
    writer.u8(negative ? 3 : 2);
    return writer.u64(magnitude);
  }
  // Through hexadecimal, which V8 converts in linear time; shifting word by word is quadratic.
  const digits = magnitude.toString(16);
  const words = Math.ceil(digits.length / 16);
  writer.varint(words * 2 + (negative ? 1 : 0));
  writer.raw(Buffer.from(digits.padStart(words * 16, "0"), "hex").reverse());
}

function readBigInt(reader: Reader): bigint {
  const head = reader.varint();
  const words = Math.floor(head / 2);
  if (words > MAX_BIGINT_WORDS) throw new ProtocolError("bad-bigint");
  reader.charge(Charge.other + words * 8);
  if (head === 1) throw new ProtocolError("bad-bigint");
  const start = reader.take(words * 8);
  if (words === 0) return 0n;
  const { buffer, position: end } = reader;
  // The highest word.
  if (buffer.readUInt32LE(end - 4) === 0 && buffer.readUInt32LE(end - 8) === 0) throw new ProtocolError("bad-bigint");
  const negative = head % 2 === 1;
  if (words > 1) return makeBigInt(negative, buffer, start, end);
  const magnitude = buffer.readBigUInt64LE(start);
  return negative ? -magnitude : magnitude;
}

/** V8's own format for values: the byte before its version, the version, and what a bigint begins with. */
const [VERSION_TAG, VERSION, BIGINT_TAG] = [0xff, 15, "Z".charCodeAt(0)];
/** With the length in front, which takes at most 5 bytes. */
const BIGINT_HEAD = 6;
const DESK_BYTES = 16 * 1024;

/** Where bigints are put for V8 to read, one behind the other. */
interface Desk {
  readonly bytes: Buffer;
  readonly deserializer: Deserializer;
  next: number;
}

let desk: Desk | undefined;

function newDesk(bytes: Buffer): Desk {
  bytes[0] = VERSION_TAG;
  bytes[1] = VERSION;
  const deserializer = new Deserializer(bytes);
  deserializer.readHeader();
  return { bytes, deserializer, next: 2 };
}

function readAtDesk(used: Desk, negative: boolean, words: Buffer, start: number, end: number): bigint {
  used.next = putBigInt(used.bytes, used.next, negative, words, start, end);
  return used.deserializer.readValue() as bigint;
}

/**
 * Whether Node reads the bytes when it is asked for a value, and has no copy of them from before. It does in every version
 * we tried, 24.14.1 to 28, but promises it nowhere. If not, each bigint has a deserializer to itself: slower, and as right.
 */
const READS_LATE = ((): boolean => {
  try {
    const tried = newDesk(Buffer.alloc(64));
    return [1, 2].every((n) => readAtDesk(tried, false, Buffer.alloc(16, n), 0, 16) === BigInt(`0x${`0${n}`.repeat(16)}`));
  } catch {
    return false;
  }
})();

/**
 * Through V8's own format, which holds the same words: by way of hexadecimal text a bigint takes six
 * times its size for a moment, and shifting word by word is quadratic. These few bytes are ours, not the worker's,
 * and every newer V8 reads version 15.
 *
 * One deserializer reads many: making one takes far longer than reading a short bigint, and a program can send 70,000
 * in one message while all others wait.
 */
function makeBigInt(negative: boolean, words: Buffer, start: number, end: number): bigint {
  const needed = BIGINT_HEAD + end - start;
  if (needed > DESK_BYTES / 2 || !READS_LATE) {
    const own = Buffer.allocUnsafeSlow(2 + needed);
    own[0] = VERSION_TAG;
    own[1] = VERSION;
    return deserialize(own.subarray(0, putBigInt(own, 2, negative, words, start, end))) as bigint;
  }
  const used = desk !== undefined && desk.next + needed <= DESK_BYTES ? desk : newDesk(desk?.bytes ?? Buffer.allocUnsafeSlow(DESK_BYTES));
  // Given back only if all goes well. After an error, as for a full stack, the two would not agree on what is next.
  desk = undefined;
  const value = readAtDesk(used, negative, words, start, end);
  desk = used;
  return value;
}

/** Returns where it ends. */
function putBigInt(to: Buffer, at: number, negative: boolean, words: Buffer, start: number, end: number): number {
  to[at++] = BIGINT_TAG;
  let rest = (end - start) * 2 + (negative ? 1 : 0);
  for (; rest > 0x7f; rest >>>= 7) to[at++] = (rest & 0x7f) | 0x80;
  to[at++] = rest;
  words.copy(to, at, start, end);
  return at + end - start;
}

/**
 * Reads the one value of a message, which may take `most`, and says what it took. Everything in it
 * is new or came apart; nothing points into the message.
 */
export function readValue(reader: Reader, most: number): { readonly value: unknown; readonly size: number } {
  reader.most = most;
  const value = read(reader, 0);
  return { value, size: reader.size };
}

/** What a worker says in front of a value that may hold a long `Uint8Array`: where the longest is. Undefined also if it says nothing. */
export function readLongest(reader: Reader): Longest | undefined {
  if (reader.buffer[reader.position] !== Tag.longInside) return undefined;
  reader.u8();
  return reader.longest();
}

/** `readValue` for one that a worker sends. It says where the longest `Uint8Array` is if the value may hold a long one, and only then. */
export function readValueOfWorker(reader: Reader, most: number): { readonly value: unknown; readonly size: number } {
  const says = reader.buffer[reader.position] === Tag.longInside;
  reader.expectLongest(readLongest(reader));
  const tag = reader.buffer[reader.position];
  const read = readValue(reader, most);
  const mayHoldLong = tag === Tag.array || tag === Tag.object || (tag === Tag.bytes && byteLength(read.value as Uint8Array) >= ALIGNED_FROM);
  if (says !== mayHoldLong || !reader.foundLongest) throw new ProtocolError("bad-field");
  return read;
}

function read(reader: Reader, depth: number): unknown {
  const tag = reader.u8();
  // Of the others, those with content charge for it together with themselves.
  if (tag < Tag.bigint) reader.charge(Charge.other);
  switch (tag) {
    case Tag.undefined:
      return undefined;
    case Tag.null:
      return null;
    case Tag.false:
      return false;
    case Tag.true:
      return true;
    case Tag.int: {
      const zigzag = reader.varint();
      return (zigzag >>> 1) ^ -(zigzag & 1);
    }
    case Tag.f64:
      return reader.f64();
    case Tag.bigint:
      return readBigInt(reader);
    case Tag.string:
      return reader.string(Charge.other);
    case Tag.date: {
      reader.charge(Charge.object);
      const time = reader.f64();
      if (!Number.isNaN(time) && !(Number.isInteger(time) && Math.abs(time) <= MAX_DATE && !Object.is(time, -0))) {
        throw new ProtocolError("bad-date");
      }
      return new Date(time);
    }
    case Tag.bytes: {
      const bytes = reader.content();
      reader.charge(Charge.bytes + bytes.length);
      return reader.isPart(bytes) ? new Uint8Array(bytes) : bytes;
    }
    case Tag.array: {
      if (depth === MAX_DEPTH) throw new ProtocolError("too-deep");
      reader.charge(Charge.object);
      const count = reader.count(1);
      // V8 makes room for 17 elements at the first one, more than the charge of a small array.
      const array = count <= 16 ? new Array<unknown>(count) : [];
      for (let i = 0; i < count; i++) {
        reader.paid(1);
        const element = read(reader, depth + 1);
        // As with the names of `Object.prototype` below.
        if (i in Array.prototype) define(array, i, element);
        else array[i] = element;
      }
      return array;
    }
    case Tag.object: {
      if (depth === MAX_DEPTH) throw new ProtocolError("too-deep");
      reader.charge(Charge.object);
      const object: Record<string, unknown> = {};
      let sparse = false;
      for (let left = reader.count(2); left > 0; left--) {
        reader.paid(2);
        const key = reader.name();
        const value = read(reader, depth + 1);
        if (!sparse && isIndex(key)) {
          // Having once had the highest index, the object keeps a table for them, for good.
          define(object, HIGHEST_INDEX, undefined);
          delete object[HIGHEST_INDEX];
          sparse = true;
        }
        if (key in Object.prototype) {
          // Assigning would call a setter, as for `__proto__`, or throw where the service has frozen
          // its built-ins.
          define(object, key, value);
        } else {
          object[key] = value;
        }
      }
      return object;
    }
    case Tag.sharedBytes:
      reader.varint();
      throw new ProtocolError("bad-shared-bytes");
    case Tag.bytesInFile: {
      const { at, length } = reader.place();
      if (reader.file === undefined) throw new ProtocolError("bad-shared-bytes");
      reader.charge(Charge.bytes + length);
      return reader.file(at, length);
    }
    default:
      throw new ProtocolError("unknown-tag");
  }
}

function define(object: object, key: string | number, value: unknown): void {
  Object.defineProperty(object, key, { value, writable: true, enumerable: true, configurable: true });
}

function refused(path: Path, what: string): ValueError {
  return new ValueError(show(path), `${what}. Only plain values cross; convert it first.`);
}

function accessor(path: Path): ValueError {
  return new ValueError(show(path), "is a getter or setter. Pass its value instead.");
}

function tooDeep(path: Path): ValueError {
  return new ValueError(show(path), `is nested deeper than ${MAX_DEPTH}, or contains itself.`);
}

/** `a Map`, `an instance of Order`. Runs no code of the value. */
function describe(value: object): string {
  if (types.isMap(value)) return "a Map";
  if (types.isSet(value)) return "a Set";
  if (types.isPromise(value)) return "a Promise";
  // A built-in one that looks plain: "an instance of Object" would not say what is wrong with it.
  if (isPlain(Object.getPrototypeOf(value))) return "not a plain object";
  for (let at = Object.getPrototypeOf(value); at !== null && !types.isProxy(at); at = Object.getPrototypeOf(at)) {
    const constructor: unknown = Object.getOwnPropertyDescriptor(at, "constructor")?.value;
    if (typeof constructor !== "function" || types.isProxy(constructor)) continue;
    const name: unknown = Object.getOwnPropertyDescriptor(constructor, "name")?.value;
    if (typeof name === "string" && name !== "") return `an instance of ${name}`;
  }
  return "not a plain object";
}

const MAX_PATH = 200;

function show(path: Path): string {
  let text = "";
  for (const step of path) {
    if (typeof step === "number") text += `[${step}]`;
    else if (!/^[\p{ID_Start}$_][\p{ID_Continue}$]*$/u.test(step)) text += `[${JSON.stringify(step)}]`;
    else text += text === "" ? step : `.${step}`;
  }
  return text.length <= MAX_PATH ? text : `${text.slice(0, MAX_PATH)}…`;
}

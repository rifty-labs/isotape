import { Buffer } from "node:buffer";
import { types } from "node:util";
import { deserialize } from "node:v8";
import { ProtocolError, ValueError } from "./errors.ts";
import { byteLength, MAX_U32, type Reader, type Writer } from "./wire.ts";

const MAX_DEPTH = 100;
/** V8's own limit for a bigint: 2^30 bits. */
const MAX_BIGINT_WORDS = 2 ** 24;
/** Up to this length shifting word by word is faster than a call into V8. It is quadratic. */
const SHORT_BIGINT_WORDS = 8;
const MAX_DATE = 8.64e15;
const HIGHEST_INDEX = 2 ** 32 - 2;

const Tag = {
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
} as const;

/**
 * What a value takes in the service's memory, roughly and never much less: the unit of
 * `valueBytes`. Text and bytes count as they are on top of these. Each is at least what the kind
 * takes in the message, so that a message is never longer than its value is large.
 */
const Charge = { other: 40, key: 128, object: 160, bytes: 256 } as const;

/**
 * The most `valueBytes` may be. Past 2^23 names in one object V8 is far slower for each further one;
 * by the charges above no value of this size has so many. The charge for long names counts on it too.
 */
export const MAX_VALUE_BYTES = 2 ** 30;

/** The id the worker knows these shared bytes by, or undefined if `value` is something else. */
export type SharedBytesId = (value: object) => number | undefined;

type Path = (string | number)[];

/**
 * Appends `value` to the message. Throws `ValueError` for anything outside the table "Values" in
 * docs/api.md, and runs no getter of the value. After an error the message is dropped.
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
  if (isPlain(prototype)) return writeEntries(writer, value, shared, path);
  if (Array.isArray(value)) {
    if (!Array.isArray(prototype)) throw refused(path, `is ${describe(value)}`);
    return writeElements(writer, value, shared, path);
  }
  if (types.isUint8Array(value)) {
    if (prototype !== Buffer.prototype && !Object.hasOwn(prototype!, "BYTES_PER_ELEMENT")) {
      throw refused(path, `is ${describe(value)}`);
    }
    if (byteLength(value) > MAX_U32) throw new ValueError(show(path), "is larger than 4 GiB.");
    writer.u8(Tag.bytes);
    return writer.bytes(value);
  }
  if (types.isDate(value) && Object.hasOwn(prototype!, "getTime")) {
    writer.u8(Tag.date);
    return writer.f64(Date.prototype.getTime.call(value));
  }
  const id = shared(value);
  if (id === undefined) throw refused(path, `is ${describe(value)}`);
  writer.u8(Tag.sharedBytes);
  writer.varint(id);
}

/** Also true for the `Object.prototype` of another realm, such as a `vm` context. */
function isPlain(prototype: object | null): boolean {
  return (
    prototype === Object.prototype ||
    prototype === null ||
    (Object.getPrototypeOf(prototype) === null && Object.hasOwn(prototype, "isPrototypeOf"))
  );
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
    if (element === undefined && !Object.hasOwn(value, i)) {
      throw new ValueError(show(path), "is a hole in an array. Put a value there, or `undefined`.");
    }
    write(writer, element, shared, path);
  }
  path.length = depth;
}

function writeEntries(writer: Writer, value: object, shared: SharedBytesId, path: Path): void {
  const depth = path.length;
  if (depth === MAX_DEPTH) throw tooDeep(path);
  if (Object.getOwnPropertySymbols(value).length > 0) {
    throw new ValueError(show(path), "has a symbol as a key. Only string keys cross.");
  }
  const keys = Object.getOwnPropertyNames(value);
  writer.u8(Tag.object);
  writer.varint(keys.length);
  for (const key of keys) {
    path[depth] = key;
    // The descriptor, not `value[key]`: a getter must be refused, not run.
    const property = Object.getOwnPropertyDescriptor(value, key)!;
    if (property.get !== undefined || property.set !== undefined) {
      throw new ValueError(show(path), "is a getter or setter. Pass its value instead.");
    }
    if (!property.enumerable) {
      throw new ValueError(show(path), "is not enumerable. Only ordinary properties cross.");
    }
    writer.string(key);
    write(writer, property.value, shared, path);
  }
  path.length = depth;
}

function writeBigInt(writer: Writer, value: bigint): void {
  const negative = value < 0n;
  const magnitude = negative ? -value : value;
  // Through hexadecimal, which V8 converts in linear time; shifting word by word is quadratic.
  const digits = magnitude === 0n ? "" : magnitude.toString(16);
  const words = Math.ceil(digits.length / 16);
  writer.u8(Tag.bigint);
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
  if (words > 0 && reader.buffer.readBigUInt64LE(reader.position - 8) === 0n) {
    throw new ProtocolError("bad-bigint");
  }
  const negative = head % 2 === 1;
  if (words > SHORT_BIGINT_WORDS) return makeBigInt(negative, reader.buffer.subarray(start, reader.position));
  let magnitude = 0n;
  for (let at = reader.position - 8; at >= start; at -= 8) {
    magnitude = (magnitude << 64n) | reader.buffer.readBigUInt64LE(at);
  }
  return negative ? -magnitude : magnitude;
}

/**
 * Through V8's own format, which holds the same words: by way of hexadecimal text a bigint takes six
 * times its size for a moment. These few bytes are ours, not the worker's, and every newer V8 reads
 * version 15.
 */
function makeBigInt(negative: boolean, words: Buffer): bigint {
  const head = [0xff, 15, "Z".charCodeAt(0)];
  let rest = words.length * 2 + (negative ? 1 : 0);
  for (; rest > 0x7f; rest >>>= 7) head.push((rest & 0x7f) | 0x80);
  head.push(rest);
  return deserialize(Buffer.concat([Buffer.from(head), words])) as bigint;
}

/**
 * Reads the one value of a message, which may take `most`, and says what it took. Everything in it
 * is new; nothing points into the message.
 */
export function readValue(reader: Reader, most: number): { readonly value: unknown; readonly size: number } {
  reader.most = most;
  const value = read(reader, 0);
  return { value, size: reader.size };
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
      const bytes = reader.bytes();
      reader.charge(Charge.bytes + bytes.length);
      return new Uint8Array(bytes);
    }
    case Tag.array: {
      if (depth === MAX_DEPTH) throw new ProtocolError("too-deep");
      reader.charge(Charge.object);
      const count = reader.count(1);
      // V8 makes room for 17 elements at the first one, more than the charge of a small array.
      const array = count <= 16 ? new Array<unknown>(count) : [];
      for (let i = 0; i < count; i++) {
        reader.paid(1);
        array[i] = read(reader, depth + 1);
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
        const key = reader.key(Charge.key);
        const value = read(reader, depth + 1);
        if (!sparse && isIndex(key)) {
          // V8 would make room for all indexes below it: 12 KiB for a lone "1000". Having once had
          // the highest index, the object keeps a table instead, for good.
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
    default:
      throw new ProtocolError("unknown-tag");
  }
}

/** Whether `key` is written as V8 writes an array index: "7", but not "07", "7.5" or "7a". */
function isIndex(key: string): boolean {
  const first = key.charCodeAt(0);
  if (!(first >= 0x30 && first <= 0x39)) return false;
  // `>>> 0` gives a whole number of 32 bits, whatever `key` is.
  const index = Number(key) >>> 0;
  return index <= HIGHEST_INDEX && String(index) === key;
}

function define(object: object, key: string | number, value: unknown): void {
  Object.defineProperty(object, key, { value, writable: true, enumerable: true, configurable: true });
}

function refused(path: Path, what: string): ValueError {
  return new ValueError(show(path), `${what}. Only plain values cross; convert it first.`);
}

function tooDeep(path: Path): ValueError {
  return new ValueError(show(path), `is nested deeper than ${MAX_DEPTH}, or contains itself.`);
}

/** `a Map`, `an instance of Order`. Runs no code of the value. */
function describe(value: object): string {
  if (types.isMap(value)) return "a Map";
  if (types.isSet(value)) return "a Set";
  if (types.isPromise(value)) return "a Promise";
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

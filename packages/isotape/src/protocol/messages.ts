import type { Buffer } from "node:buffer";
import { ProtocolError } from "./errors.ts";
import { readLongest, readValueOfWorker, type SharedBytesId, writeValue } from "./value.ts";
import { type Apart, type Longest, Reader, type Writer } from "./wire.ts";

/** What a message is. The numbers are the wire's; docs/protocol.md has the table. */
export const Kind = {
  hello: 1,
  // To the worker.
  start: 2,
  answer: 3,
  cancel: 4,
  prepare: 5,
  text: 6,
  bytes: 7,
  environment: 8,
  release: 9,
  loadAhead: 10,
  // To the service.
  unavailable: 17,
  call: 18,
  ended: 19,
  leaving: 20,
  wornOut: 21,
  taken: 22,
  back: 23,
} as const;

/** Raised with every change of the format; both sides must have the same. A test fails if vectors.json changes without it. */
export const PROTOCOL_VERSION = 3;
const GREETING = "isotape\0";

/**
 * The longest name, message, stack or code of a program's error, in UTF-16 units. The worker cuts what the system lacks
 * for the sandbox there too.
 */
export const MAX_ERROR_TEXT = 8192;
/** The most an `Ended` holds beside value and output: the four texts of an error, and some numbers. */
export const ENDED_ROOM = 4 * (MAX_ERROR_TEXT * 2 + 8) + 64;
/** The most a `Call` holds beside the value. */
export const CALL_ROOM = 10;

/** The most a `taken` holds. */
export const TAKEN_ROOM = 5;

/** The most a `worn-out` holds. */
export const WORN_OUT_ROOM = 5;

/**
 * A run gets no more answers while so many bytes of them are on their way to its worker or wait there: a program that
 * computes takes none, and no limit of the run counts them.
 */
export const ANSWER_WINDOW = 4 * 1024 * 1024;
/**
 * The least a worker says at once that a program has taken. It must be less than the window: what is not said yet
 * would hold up the next answer for ever.
 */
export const TAKEN_STEP = ANSWER_WINDOW / 2;

/** What the isolate of a run is made with. */
export interface HeapLimits {
  readonly heapMiB: number;
  readonly buffersMiB: number;
}

export interface SetupLimits extends HeapLimits {
  readonly cpuMs: number;
  readonly wallMs: number;
}

export interface RunLimits extends SetupLimits {
  readonly outputBytes: number;
  readonly valueBytes: number;
  readonly hostCalls: number;
}

/** What is kept ready before there is a run for it. The place of each is its number in the protocol. */
export const keepReadyNames = ["nothing", "auto", "everything"] as const;
export type KeepReady = (typeof keepReadyNames)[number];

/** Numbers here are in the ranges of docs/api.md: the caller has checked them. */
export interface Start {
  /** The same for all runs of one tenant, and different for two tenants with runs at a time. */
  readonly tenant: number;
  /** The id of the program's text. */
  readonly code: number;
  /** Modules it may import: exact name, and the id of the text. */
  readonly modules: readonly (readonly [name: string, text: number])[];
  readonly environment?: number | undefined;
  /** What the worker may make ahead for the next run like this one. */
  readonly keepReady: KeepReady;
  /** The body of what `encodeInput` gave. */
  readonly input: Uint8Array;
  /** Names of the host functions. A call refers to one by its place here. */
  readonly host: readonly string[];
  readonly limits: RunLimits;
}

export interface Prepare {
  readonly trustedCode: string;
  readonly modules: readonly (readonly [name: string, source: string])[];
  readonly limits: SetupLimits;
}

export type ErrorCode = string | number | undefined;

export type Answer =
  | { readonly type: "value"; readonly value: unknown }
  /** The host function threw `ErrorForGuest`. */
  | { readonly type: "error"; readonly message: string; readonly code: ErrorCode }
  /** It threw anything else, or returned what cannot cross. The program learns no more than that. */
  | { readonly type: "failed" };

export interface ProgramError {
  readonly name: string;
  readonly message: string;
  readonly stack: string;
  readonly code?: string | number;
}

const limitNames = ["memory", "cpu", "wall", "value", "process-memory", "process-memory-of-all"] as const;

export type Outcome =
  | { readonly type: "ok"; readonly value: unknown }
  | { readonly type: "error"; readonly error: ProgramError }
  | { readonly type: "limit"; readonly limit: (typeof limitNames)[number] }
  | { readonly type: "cancelled" }
  /** Nothing of the program ran: the input does not fit into its memory limits. */
  | { readonly type: "input-too-large" }
  /** Nothing of the program ran: the environment needs limits of at least this. */
  | { readonly type: "limits-too-small"; readonly heapMiB: number; readonly buffersMiB: number }
  /** Of a preparation. V8 trusts these bytes blindly: send them to workers, show them to nobody. */
  | { readonly type: "environment"; readonly state: Uint8Array }
  /** Of a preparation: the setup left something that cannot be stored. */
  | { readonly type: "cannot-be-kept"; readonly message: string }
  /** Nothing of it has begun, and nothing will: the process is leaving, or too worn out for one more. Give it to another. */
  | { readonly type: "not-begun" }
  | { readonly type: "no-room" };

export interface Ended {
  readonly outcome: Outcome;
  readonly stdout: Buffer;
  readonly stderr: Buffer;
  readonly truncated: boolean;
  /** The program did not stop, and its thread goes on. */
  readonly stays: boolean;
  /** The program has finished, and its thread makes the compiled forms for the next runs. `back` comes when that is done. */
  readonly makesForms: boolean;
  /** The program has ended and held much, and its thread gives that back. `back` comes when it is gone. */
  readonly clearsUp: boolean;
  /** In the process, until its code began to run or was given up. */
  readonly waitedMs: number;
  readonly wallMs: number;
  readonly cpuMs: number;
  /** Host calls that still waited for room when the program ended. Nobody can say it if the thread goes on. */
  readonly callsNotSent: number | undefined;
}

export interface Call {
  readonly call: number;
  readonly fn: number;
  readonly value: unknown;
  /** What the value takes, as `valueBytes` counts. */
  readonly size: number;
}

export interface Unavailable {
  readonly what: "sandbox" | "other";
  readonly message: string;
}

export function writeHello(writer: Writer): void {
  for (let i = 0; i < GREETING.length; i++) writer.u8(GREETING.charCodeAt(i));
  for (let shift = 0; shift < 32; shift += 8) writer.u8((PROTOCOL_VERSION >>> shift) & 0xff);
}

/** Only greeting and version have a fixed place, so that any two releases can tell each other apart. */
export function readHello(body: Buffer): void {
  if (body.length < 12 || body.toString("latin1", 0, 8) !== GREETING) throw new ProtocolError("no-hello");
  if (body.readUInt32LE(8) !== PROTOCOL_VERSION) throw new ProtocolError("wrong-version");
  if (body.length > 12) throw new ProtocolError("trailing-bytes");
}

/** Everything but the input, which follows. */
export function writeStart(writer: Writer, start: Start): void {
  const { limits } = start;
  writer.varint(start.tenant);
  writer.varint(start.environment ?? 0);
  writer.u8(keepReadyNames.indexOf(start.keepReady));
  writeSetupLimits(writer, limits);
  writer.varint(limits.outputBytes);
  writer.varint(limits.valueBytes);
  writer.varint(limits.hostCalls);
  writer.varint(start.code);
  writer.varint(start.modules.length);
  for (const [name, module] of start.modules) {
    writer.string(name);
    writer.varint(module);
  }
  writer.varint(start.host.length);
  for (const name of start.host) writer.string(name);
  writer.align();
}

function writeSetupLimits(writer: Writer, limits: SetupLimits): void {
  writer.varint(limits.heapMiB);
  writer.varint(limits.buffersMiB);
  writer.varint(limits.cpuMs);
  writer.varint(limits.wallMs);
}

export function writePrepare(writer: Writer, prepare: Prepare): void {
  writeSetupLimits(writer, prepare.limits);
  writer.string(prepare.trustedCode);
  writer.varint(prepare.modules.length);
  for (const [name, source] of prepare.modules) {
    writer.string(name);
    writer.string(source);
  }
}

export function writeLoadAhead(writer: Writer, { heapMiB, buffersMiB }: HeapLimits): void {
  writer.varint(heapMiB);
  writer.varint(buffersMiB);
}

export function writeAnswer(writer: Writer, call: number, answer: Answer, sharedBytesId: SharedBytesId): void {
  writer.varint(call);
  switch (answer.type) {
    case "value":
      writer.u8(0);
      return writeValue(writer, answer.value, sharedBytesId);
    case "error":
      writer.u8(1);
      writer.string(answer.message);
      if (answer.code === undefined) return writer.u8(0);
      if (typeof answer.code === "string") {
        writer.u8(1);
        return writer.string(answer.code);
      }
      writer.u8(2);
      return writer.f64(answer.code);
    case "failed":
      return writer.u8(2);
  }
}

export function readUnavailable(body: Buffer): Unavailable {
  const reader = new Reader(body);
  const what = reader.u8();
  if (what > 1) throw new ProtocolError("bad-field");
  const message = reader.string(0);
  reader.end();
  return { what: what === 0 ? "sandbox" : "other", message };
}

export function readLeaving(body: Buffer): void {
  new Reader(body).end();
}

/** The number of the tenant whose programs have left the most. */
export function readWornOut(body: Buffer): number {
  const reader = new Reader(body);
  const tenant = reader.varint();
  reader.end();
  return tenant;
}

/** How many bytes of answers the program has taken since the last time. */
export function readTaken(body: Buffer): number {
  const reader = new Reader(body);
  const bytes = reader.varint();
  reader.end();
  // Less would let a worker keep the service busy with nothing.
  if (bytes < TAKEN_STEP) throw new ProtocolError("bad-field");
  return bytes;
}

/** Where the longest `Uint8Array` of a message is, if it is known from the first bytes of it. */
export function findLongest(kind: number, first: Buffer): Longest | undefined {
  const reader = new Reader(first);
  try {
    if (kind === Kind.call) {
      reader.varint();
      reader.varint();
    } else if (kind !== Kind.ended || reader.u8() !== 0) return undefined;
    return readLongest(reader);
  } catch {
    // They are not all there, or wrong: whoever reads the whole message finds out.
    return undefined;
  }
}

export function readCall(body: Buffer, valueBytes: number, apart?: Apart): Call {
  const reader = new Reader(body, apart);
  const call = reader.varint();
  const fn = reader.varint();
  const { value, size } = readValueOfWorker(reader, valueBytes);
  reader.end();
  return { call, fn, value, size };
}

/** The ends of a run of which something was in memory. */
const hadBegun: ReadonlySet<Outcome["type"]> = new Set(["ok", "error", "limit", "cancelled", "input-too-large"]);

export function readEnded(body: Buffer, valueBytes: number, apart?: Apart): Ended {
  const reader = new Reader(body, apart);
  const outcome = readOutcome(reader, valueBytes);
  const stdout = reader.bytes();
  const stderr = reader.bytes();
  const flags = reader.u8();
  const stays = (flags & 2) !== 0;
  // The sum of 1, 2, 4, 8 and 16, and 2 excludes 4, 8 and 16.
  if (flags > 29 || (stays && flags > 3)) throw new ProtocolError("bad-field");
  const waitedMs = readDuration(reader);
  const wallMs = readDuration(reader);
  const cpuMs = readDuration(reader);
  let callsNotSent = stays ? undefined : 0;
  if ((flags & 4) !== 0) {
    callsNotSent = reader.varint();
    if (callsNotSent === 0) throw new ProtocolError("bad-field");
  }
  reader.end();
  const truncated = (flags & 1) !== 0;
  const makesForms = (flags & 8) !== 0;
  // Only of a program that came to its result.
  if (makesForms && outcome.type !== "ok") throw new ProtocolError("bad-field");
  const clearsUp = (flags & 16) !== 0;
  if (clearsUp && !hadBegun.has(outcome.type)) throw new ProtocolError("bad-field");
  return { outcome, stdout, stderr, truncated, stays, makesForms, clearsUp, waitedMs, wallMs, cpuMs, callsNotSent };
}

function readOutcome(reader: Reader, valueBytes: number): Outcome {
  switch (reader.u8()) {
    case 0:
      return { type: "ok", value: readValueOfWorker(reader, valueBytes).value };
    case 1:
      return { type: "error", error: readProgramError(reader) };
    case 2: {
      const limit = limitNames[reader.u8()];
      if (limit === undefined) throw new ProtocolError("bad-field");
      return { type: "limit", limit };
    }
    case 3:
      return { type: "cancelled" };
    case 4:
      return { type: "input-too-large" };
    case 5:
      return { type: "limits-too-small", heapMiB: reader.varint(), buffersMiB: reader.varint() };
    case 6:
      return { type: "environment", state: reader.bytes() };
    case 7:
      return { type: "cannot-be-kept", message: readErrorText(reader) };
    case 8:
      return { type: "not-begun" };
    case 9:
      return { type: "no-room" };
    default:
      throw new ProtocolError("bad-field");
  }
}

function readProgramError(reader: Reader): ProgramError {
  const error = { name: readErrorText(reader), message: readErrorText(reader), stack: readErrorText(reader) };
  switch (reader.u8()) {
    case 0:
      return error;
    case 1:
      return { ...error, code: readErrorText(reader) };
    case 2:
      return { ...error, code: reader.f64() };
    default:
      throw new ProtocolError("bad-field");
  }
}

function readErrorText(reader: Reader): string {
  const text = reader.string(0);
  if (text.length > MAX_ERROR_TEXT) throw new ProtocolError("too-large");
  return text;
}

function readDuration(reader: Reader): number {
  const ms = reader.f64();
  if (!(ms >= 0 && ms < Infinity)) throw new ProtocolError("bad-field");
  return ms;
}

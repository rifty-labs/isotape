import type { Buffer } from "node:buffer";
import { ProtocolError } from "./errors.ts";
import { cutBody, cutMessage, type Frame, FrameReader } from "./frame.ts";
import {
  type Answer,
  type Call,
  CALL_ROOM,
  type Ended,
  ENDED_ROOM,
  Kind,
  type Outcome,
  type Prepare,
  readCall,
  readEnded,
  readHello,
  readUnavailable,
  type Start,
  type Unavailable,
  writeAnswer,
  writeHello,
  writePrepare,
  writeStart,
} from "./messages.ts";
import { type SharedBytesId, writeValue } from "./value.ts";
import { HEADER_BYTES, MAX_U32, Writer } from "./wire.ts";

/** Setup code has no output limit of its own; this is the default of a run. */
const PREPARE_OUTPUT_BYTES = 1024 * 1024;

export type FromWorker =
  /** The worker is up. Nothing of any program has run before this. */
  | { readonly type: "ready" }
  /** The worker cannot run programs, and is about to end. */
  | ({ readonly type: "unavailable" } & Unavailable)
  | ({ readonly type: "call"; readonly run: number } & Call)
  /** The last message about this run. What its calls still get as an answer goes nowhere. */
  | ({ readonly type: "ended"; readonly run: number } & Ended);

/** What the worker owes for one id. */
interface Work {
  readonly outcomes: ReadonlySet<Outcome["type"]>;
  readonly functions: number;
  readonly hostCalls: number;
  readonly valueBytes: number;
  readonly outputBytes: number;
  /** Most bytes of the last message. */
  readonly endedBytes: number;
  /** Calls without an answer, with the size of their argument. */
  readonly calls: Map<number, number>;
  callsSize: number;
  cancelled: boolean;
}

const ofRun = new Set(["ok", "error", "limit", "cancelled", "input-too-large", "limits-too-small"] as const);
const ofPreparation = new Set(["environment", "cannot-be-kept", "error", "limit"] as const);

const inputs = new Writer();

/**
 * Copies the input of a run, before it is known which process will get it. Throws `ValueError` if
 * it cannot cross.
 */
export function encodeInput(input: unknown, sharedBytesId: SharedBytesId): Uint8Array {
  inputs.begin();
  writeValue(inputs, input, sharedBytesId);
  return inputs.finish().subarray(HEADER_BYTES);
}

/**
 * The service's end of the pipe to one worker process: gives the frames to write, and reads what
 * the worker sends, holding it to the state of its runs. Does no input or output itself.
 *
 * Texts, shared bytes and environments are **objects**. The caller gives them ids, from 1 to
 * 2^32-1, that mean the same in every process and are not used twice at a time.
 *
 * Frames may be sent in turns with those of other messages, so that none holds up the others. Three
 * rules bind the order: messages with the same id go one after the other; one that names an object
 * goes after the one that brought it; `release` goes after every message that names the object.
 */
export class Session {
  readonly #writer = new Writer();
  readonly #reader = new FrameReader();
  readonly #sharedBytesId: SharedBytesId;
  readonly #work = new Map<number, Work>();
  readonly #objects = new Set<number>();
  #lastWork: number;
  #greeted = false;
  #broken: ProtocolError | undefined;

  /**
   * `sharedBytesId` finds the handles in what host functions return. The first run gets the id after
   * `lastRun`.
   */
  constructor(sharedBytesId: SharedBytesId, lastRun = 0) {
    this.#sharedBytesId = sharedBytesId;
    this.#lastWork = lastRun;
  }

  /** The first frames to write. Others may follow at once, without waiting for the worker. */
  hello(): Frame[] {
    this.#writer.begin();
    writeHello(this.#writer);
    return cutMessage(Kind.hello, 0, this.#writer.finish());
  }

  /** Whether the worker has been sent this text, these shared bytes or this environment. */
  has(object: number): boolean {
    return this.#objects.has(object);
  }

  /** The worker must have the texts and the environment, and all shared bytes in the input. */
  start(start: Start): { readonly run: number; readonly frames: Frame[] } {
    this.#mustHave(start.code);
    for (const [, text] of start.modules) this.#mustHave(text);
    if (start.environment !== undefined) this.#mustHave(start.environment);
    this.#writer.begin();
    writeStart(this.#writer, start);
    const { hostCalls, valueBytes, outputBytes } = start.limits;
    const run = this.#add({
      outcomes: ofRun,
      functions: start.host.length,
      hostCalls,
      valueBytes,
      outputBytes,
      endedBytes: valueBytes + outputBytes + ENDED_ROOM,
    });
    return { run, frames: cutMessage(Kind.start, run, this.#writer.finish(), start.input) };
  }

  prepare(prepare: Prepare): { readonly run: number; readonly frames: Frame[] } {
    this.#writer.begin();
    writePrepare(this.#writer, prepare);
    // The stored state holds no more than the setup was allowed to make.
    const stateBytes = (prepare.limits.heapMiB + prepare.limits.buffersMiB) * 1024 * 1024;
    const run = this.#add({
      outcomes: ofPreparation,
      functions: 0,
      hostCalls: 0,
      valueBytes: 0,
      outputBytes: PREPARE_OUTPUT_BYTES,
      endedBytes: stateBytes + PREPARE_OUTPUT_BYTES + ENDED_ROOM,
    });
    return { run, frames: cutMessage(Kind.prepare, run, this.#writer.finish()) };
  }

  /**
   * The answer to a host call. Undefined when the run has ended: it goes nowhere. Throws
   * `ValueError` if the value cannot cross; the call still waits for an answer then.
   */
  answer(run: number, call: number, answer: Answer): Frame[] | undefined {
    const work = this.#work.get(run);
    if (work === undefined) return undefined;
    const size = work.calls.get(call);
    if (size === undefined) throw new Error(`Host call ${call} of run ${run} is not waiting for an answer`);
    this.#writer.begin();
    writeAnswer(this.#writer, call, answer, this.#sharedBytesId);
    work.calls.delete(call);
    work.callsSize -= size;
    return cutMessage(Kind.answer, run, this.#writer.finish());
  }

  /** Undefined when the run has ended or was cancelled before. */
  cancel(run: number): Frame[] | undefined {
    const work = this.#work.get(run);
    if (work === undefined || work.cancelled) return undefined;
    work.cancelled = true;
    return this.#empty(Kind.cancel, run);
  }

  /** Source text of a program or a module. Runs name it by its id. */
  loadText(object: number, source: string): Frame[] {
    this.#bring(object);
    this.#writer.begin();
    this.#writer.string(source);
    return cutMessage(Kind.text, object, this.#writer.finish());
  }

  /** `bytes` must not change until the frames are written. */
  shareBytes(object: number, bytes: Uint8Array): Frame[] {
    this.#bring(object);
    return cutBody(Kind.bytes, object, bytes);
  }

  /** Only for the state a preparation gave: V8 trusts these bytes blindly. */
  loadEnvironment(object: number, state: Uint8Array): Frame[] {
    this.#bring(object);
    return cutBody(Kind.environment, object, state);
  }

  /** The worker forgets a text, shared bytes or an environment. Runs that have it keep it. */
  release(object: number): Frame[] {
    this.#mustHave(object);
    this.#objects.delete(object);
    return this.#empty(Kind.release, object);
  }

  /**
   * Reads what the pipe gave and hands on each message that is complete. Throws `ProtocolError` at
   * the first wrong byte, and again at every later call; the messages before it stand. `deliver` must
   * not throw: the rest of the chunk would be lost.
   */
  receive(chunk: Buffer, deliver: (message: FromWorker) => void): void {
    if (this.#broken !== undefined) throw this.#broken;
    try {
      this.#reader.receive(chunk, this.#limit, (kind, id, body) => deliver(this.#accept(kind, id, body)));
    } catch (error) {
      if (error instanceof ProtocolError) this.#broken = error;
      throw error;
    }
  }

  readonly #limit = (kind: number, id: number): number => {
    if (!this.#greeted && kind !== Kind.hello) throw new ProtocolError("no-hello");
    switch (kind) {
      case Kind.hello:
      case Kind.unavailable:
        if (id !== 0 || (kind === Kind.hello && this.#greeted)) throw new ProtocolError("out-of-order");
        return ENDED_ROOM;
      case Kind.call:
        return this.#expect(id).valueBytes + CALL_ROOM;
      case Kind.ended:
        // A call that has begun to arrive has to arrive whole before the end.
        if (this.#reader.isPartial(Kind.call, id)) throw new ProtocolError("out-of-order");
        return this.#expect(id).endedBytes;
      default:
        throw new ProtocolError("unknown-kind");
    }
  };

  #accept(kind: number, id: number, body: Buffer): FromWorker {
    switch (kind) {
      case Kind.hello:
        readHello(body);
        this.#greeted = true;
        return { type: "ready" };
      case Kind.unavailable:
        return { type: "unavailable", ...readUnavailable(body) };
      case Kind.call:
        return { type: "call", run: id, ...this.#acceptCall(this.#expect(id), body) };
      default:
        return { type: "ended", run: id, ...this.#acceptEnded(id, body) };
    }
  }

  #acceptCall(work: Work, body: Buffer): Call {
    if (work.calls.size >= work.hostCalls) throw new ProtocolError("too-many-calls");
    // The arguments of all calls in flight share one limit.
    const call = readCall(body, work.valueBytes - work.callsSize);
    if (call.fn >= work.functions) throw new ProtocolError("unknown-call");
    if (work.calls.has(call.call)) throw new ProtocolError("call-in-use");
    work.calls.set(call.call, call.size);
    work.callsSize += call.size;
    return call;
  }

  #acceptEnded(id: number, body: Buffer): Ended {
    const work = this.#expect(id);
    const ended = readEnded(body, work.valueBytes);
    const { type } = ended.outcome;
    if (!work.outcomes.has(type) || (type === "cancelled" && !work.cancelled)) {
      throw new ProtocolError("out-of-order");
    }
    if (ended.stdout.length + ended.stderr.length > work.outputBytes) throw new ProtocolError("too-large");
    this.#work.delete(id);
    return ended;
  }

  #expect(id: number): Work {
    const work = this.#work.get(id);
    if (work === undefined) throw new ProtocolError("unknown-run");
    return work;
  }

  #add(work: Omit<Work, "calls" | "callsSize" | "cancelled">): number {
    // No run outlives the 2^32 after it. The worker would refuse the id as `run-in-use`.
    this.#lastWork = this.#lastWork === MAX_U32 ? 1 : this.#lastWork + 1;
    this.#work.set(this.#lastWork, { ...work, calls: new Map(), callsSize: 0, cancelled: false });
    return this.#lastWork;
  }

  #bring(object: number): void {
    if (this.#objects.has(object)) throw new Error(`The worker has an object ${object} already`);
    this.#objects.add(object);
  }

  #mustHave(object: number): void {
    if (!this.#objects.has(object)) throw new Error(`The worker has no object ${object}`);
  }

  #empty(kind: number, id: number): Frame[] {
    this.#writer.begin();
    return cutMessage(kind, id, this.#writer.finish());
  }
}

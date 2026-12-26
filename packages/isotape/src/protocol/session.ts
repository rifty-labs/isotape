import { Buffer } from "node:buffer";
import { ProtocolError } from "./errors.ts";
import { cutBody, cutMessage, type Frame, FrameReader } from "./frame.ts";
import { composeLoose, type Loose } from "./loose.ts";
import {
  type Answer,
  type Call,
  CALL_ROOM,
  type Ended,
  ENDED_ROOM,
  findLongest,
  type HeapLimits,
  Kind,
  type Outcome,
  type Prepare,
  readCall,
  readEnded,
  readHello,
  readLeaving,
  readTaken,
  readUnavailable,
  readWornOut,
  type RunLimits,
  type Start,
  TAKEN_ROOM,
  type Unavailable,
  WORN_OUT_ROOM,
  writeAnswer,
  writeHello,
  writeLoadAhead,
  writePrepare,
  writeStart,
} from "./messages.ts";
import { type SharedBytesId, writeValue } from "./value.ts";
import { type Apart, compose, HEADER_BYTES, type Long, MAX_U32 } from "./wire.ts";

/** Setup code has no output limit of its own; this is the default of a run. */
const PREPARE_OUTPUT_BYTES = 1024 * 1024;

export type FromWorker =
  /** The worker is up, and can run programs. Nothing of any program has run before this. */
  | { readonly type: "ready" }
  /** Comes instead of `ready`: the worker cannot run programs, and is about to end. */
  | ({ readonly type: "unavailable" } & Unavailable)
  /** The worker takes nothing more. End it when nothing is left in it; it ends itself after 10 seconds. */
  | { readonly type: "leaving" }
  /**
   * The same without a deadline: programs that are gone have left too much in it, and those of `tenant` the most. That is any
   * number if the worker lies. `leaving` may still follow.
   */
  | { readonly type: "worn-out"; readonly tenant: number }
  | ({ readonly type: "call"; readonly run: number } & Call)
  /** The program was given answers whose messages have so many bytes together, since this was said last. */
  | { readonly type: "taken"; readonly run: number; readonly bytes: number }
  /** What its calls still get as an answer goes nowhere. The last message about this run, unless its thread `stays`, `makesForms` or `clearsUp`. */
  | ({ readonly type: "ended"; readonly run: number } & Ended)
  /** The thread that went on is back. Never comes for one that is lost. */
  | { readonly type: "back"; readonly run: number };

/** What the worker owes for one id. */
interface Work {
  readonly outcomes: ReadonlySet<Outcome["type"]>;
  readonly functions: number;
  readonly hostCalls: number;
  readonly valueBytes: number;
  readonly outputBytes: number;
  /** The limits that its environment may need more than. Undefined without one. */
  readonly environmentIn: RunLimits | undefined;
  /** Most bytes of the state it gives. */
  readonly stateBytes: number;
  /** Most bytes of the last message. */
  readonly endedBytes: number;
  /** Calls without an answer, with the size of their argument. */
  readonly calls: Map<number, number>;
  callsSize: number;
  /** Whether there was a call: then the program did run. */
  called: boolean;
  cancelled: boolean;
  /** Whether the worker has all that began it. Before that it cannot know of it. */
  sent: boolean;
}

const ofRun = new Set(["ok", "error", "limit", "cancelled", "input-too-large", "limits-too-small", "not-begun", "no-room"] as const);
const ofPreparation = new Set(["environment", "cannot-be-kept", "error", "limit", "cancelled", "not-begun"] as const);
/** The ends of a program that was told to stop. */
const ofStopped: ReadonlySet<Outcome["type"]> = new Set(["limit", "cancelled", "input-too-large"]);
const nothingRan: ReadonlySet<Outcome["type"]> = new Set(["input-too-large", "limits-too-small", "not-begun", "no-room"]);

/**
 * Writes the input of a run, before it is known which process will get it. Its long bytes are still to be copied, see
 * `Loose`. Throws `ValueError` if it cannot cross.
 */
export function encodeInput(input: unknown, sharedBytesId: SharedBytesId): Loose {
  return composeLoose((writer) => writeValue(writer, input, sharedBytesId));
}

/** Puts long bytes into the worker's file, and says where. Undefined if they have to go in the message. */
export type Put = (long: readonly Long[]) => readonly number[] | undefined;

/**
 * The service's end of the pipe to one worker process: gives the frames to write, and reads what
 * the worker sends, holding it to the state of its runs. Does no input or output itself.
 *
 * Texts, shared bytes and environments are **objects**. The caller gives them ids, from 1 to
 * 2^32-1, that mean the same in every process and are not used twice at a time.
 *
 * Frames may be sent in turns with those of other messages, so that none holds up the others. Three
 * rules bind the order: messages about the same run go one after the other, and so do those about the
 * same object, but `cancel` may overtake an answer; one that names an object goes after the one that
 * brought it; `release` goes after every message that names the object. A run and an object may have
 * the same id and nothing to do with each other.
 *
 * A message larger than `MAX_BODY` is refused with `ValueError`, and nothing has changed then.
 */
export class Session {
  readonly #reader = new FrameReader(findLongest);
  readonly #sharedBytesId: SharedBytesId;
  readonly #work = new Map<number, Work>();
  /** Runs that have ended, and whose threads are not back. No other one gets such an id. */
  readonly #staying = new Set<number>();
  readonly #objects = new Set<number>();
  /** The next run gets the id after this one. For tests. */
  lastRun = 0;
  /** What the worker has said of itself so far. */
  #stage: "nothing" | "ready" | "unavailable" = "nothing";
  #leaving = false;
  #wornOut = false;
  /** And has said whose programs did it. */
  #isKnownByWhom = false;
  #broken: { readonly error: unknown } | undefined;

  /** `sharedBytesId` finds the handles in what host functions return. */
  constructor(sharedBytesId: SharedBytesId) {
    this.#sharedBytesId = sharedBytesId;
  }

  /** The first frames to write. Others may follow at once, without waiting for the worker. */
  hello(): Frame[] {
    return cutMessage(Kind.hello, 0, compose(writeHello));
  }

  /** For the tests: the runs the worker owes an end, and what it has sent of each. */
  get state() {
    return {
      partial: this.#reader.partial,
      takesMore: this.#takesMore,
      staying: [...this.#staying],
      runs: [...this.#work].map(([id, { calls, callsSize }]) => ({ id, calls: calls.size, callsSize })),
    };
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
    const message = compose((writer) => writeStart(writer, start));
    const { hostCalls, valueBytes, outputBytes } = start.limits;
    const work = {
      outcomes: ofRun,
      functions: start.host.length,
      hostCalls,
      valueBytes,
      outputBytes,
      environmentIn: start.environment === undefined ? undefined : start.limits,
      stateBytes: 0,
      endedBytes: valueBytes + outputBytes + ENDED_ROOM,
    };
    return this.#add(work, Kind.start, message, start.input);
  }

  prepare(prepare: Prepare): { readonly run: number; readonly frames: Frame[] } {
    const message = compose((writer) => writePrepare(writer, prepare));
    // The stored state holds no more than the setup was allowed to make.
    const stateBytes = (prepare.limits.heapMiB + prepare.limits.buffersMiB) * 1024 * 1024;
    const work = {
      outcomes: ofPreparation,
      functions: 0,
      hostCalls: 0,
      valueBytes: 0,
      outputBytes: PREPARE_OUTPUT_BYTES,
      environmentIn: undefined,
      stateBytes,
      endedBytes: stateBytes + PREPARE_OUTPUT_BYTES + ENDED_ROOM,
    };
    return this.#add(work, Kind.prepare, message);
  }

  /**
   * The answer to a host call. Undefined when the run has ended or was cancelled: it goes nowhere. Throws
   * `ValueError` if the value cannot cross; the call still waits for an answer then. `put` is asked if there are long
   * bytes in it.
   */
  answer(run: number, call: number, answer: Answer, put?: Put): Frame[] | undefined {
    const work = this.#work.get(run);
    if (work === undefined) return undefined;
    const size = work.calls.get(call);
    if (size === undefined) throw new Error(`Host call ${call} of run ${run} is not waiting for an answer`);
    const loose = composeLoose((writer) => writeAnswer(writer, call, answer, this.#sharedBytesId));
    // What the answer is made of can be code of the service, and that may have cancelled the run.
    if (work.cancelled) return undefined;
    const places = loose.long.length === 0 ? undefined : put?.(loose.long);
    const frames = cutMessage(Kind.answer, run, places === undefined ? loose.whole() : loose.named(places));
    work.calls.delete(call);
    work.callsSize -= size;
    return frames;
  }

  /** Undefined when the run has ended or was cancelled before. */
  cancel(run: number): Frame[] | undefined {
    const work = this.#work.get(run);
    if (work === undefined || work.cancelled) return undefined;
    work.cancelled = true;
    return empty(Kind.cancel, run);
  }

  /**
   * The pipe has all frames of its `start` or `prepare`. Until this is called no word about the run is taken: pieces of one
   * would stay for good if the run is forgotten.
   */
  sent(run: number): void {
    this.#work.get(run)!.sent = true;
  }

  /** The frames of its `start` were not written, and never will be. */
  forget(run: number): void {
    this.#work.delete(run);
  }

  /** Source text of a program or a module. Runs name it by its id. */
  loadText(object: number, source: string): Frame[] {
    return this.#bring(object, cutMessage(Kind.text, object, compose((writer) => writer.string(source))));
  }

  /** `bytes` must not change until the frames are written. */
  shareBytes(object: number, bytes: Uint8Array): Frame[] {
    return this.#bring(object, cutBody(Kind.bytes, object, bytes));
  }

  /** Only for the state a preparation gave: V8 trusts these bytes blindly. */
  loadEnvironment(object: number, state: Uint8Array): Frame[] {
    return this.#bring(object, cutBody(Kind.environment, object, state));
  }

  /** The worker loads this environment now, for a first run with these limits. Once, and before any run. */
  loadAhead(object: number, limits: HeapLimits): Frame[] {
    this.#mustHave(object);
    return cutMessage(Kind.loadAhead, object, compose((writer) => writeLoadAhead(writer, limits)));
  }

  /** The worker forgets a text, shared bytes or an environment. Runs that have it keep it. */
  release(object: number): Frame[] {
    this.#mustHave(object);
    this.#objects.delete(object);
    return empty(Kind.release, object);
  }

  /**
   * Reads what the pipe gave and hands on each message that is complete. Throws `ProtocolError` at
   * the first wrong byte; the messages before it stand. Any error ends the session, one of `deliver`
   * or of the system too, and is thrown again at every later call: the rest of the chunk is lost.
   *
   * Gives back what is left of the chunk if `isOver` said so after a message of several pieces: that has to come first
   * at the next call.
   */
  receive(chunk: Buffer, deliver: (message: FromWorker) => void, isOver?: () => boolean): Buffer | undefined {
    if (this.#broken !== undefined) throw this.#broken.error;
    try {
      return this.#reader.receive(chunk, this.#limit, (kind, id, body, apart) => deliver(this.#accept(kind, id, body, apart)), isOver);
    } catch (error) {
      this.#broken = { error };
      throw error;
    }
  }

  readonly #limit = (kind: number, id: number): number => {
    if (this.#stage !== "ready") {
      if (this.#stage === "unavailable") throw new ProtocolError("out-of-order");
      if (kind !== Kind.hello && kind !== Kind.unavailable) throw new ProtocolError("no-hello");
    }
    switch (kind) {
      case Kind.hello:
      case Kind.unavailable:
        // One of the two, and once. `unavailable` says that nothing has run, so that the caller may try again: from a
        // worker that was ready it may come from a program that owns it.
        if (id !== 0 || this.#stage === "ready") throw new ProtocolError("out-of-order");
        // Also for a longer greeting of another version, which is `wrong-version`.
        return ENDED_ROOM;
      case Kind.leaving:
        if (id !== 0 || this.#leaving) throw new ProtocolError("out-of-order");
        return 0;
      case Kind.wornOut:
        if (id !== 0 || this.#leaving || this.#isKnownByWhom) throw new ProtocolError("out-of-order");
        return WORN_OUT_ROOM;
      case Kind.back:
        if (!this.#staying.has(id)) throw new ProtocolError("unknown-run");
        return 0;
      case Kind.call:
        if (this.#reader.isPartial(Kind.ended, id)) throw new ProtocolError("out-of-order");
        return this.#expect(id).valueBytes + CALL_ROOM;
      case Kind.taken:
        if (this.#reader.isPartial(Kind.ended, id)) throw new ProtocolError("out-of-order");
        if (this.#expect(id).hostCalls === 0) throw new ProtocolError("out-of-order");
        return TAKEN_ROOM;
      case Kind.ended:
        // What has begun to arrive about the run has to arrive whole before the end.
        if (this.#reader.isPartial(Kind.call, id) || this.#reader.isPartial(Kind.taken, id)) {
          throw new ProtocolError("out-of-order");
        }
        return this.#expect(id).endedBytes;
      default:
        throw new ProtocolError("unknown-kind");
    }
  };

  #accept(kind: number, id: number, body: Buffer, apart: Apart | undefined): FromWorker {
    switch (kind) {
      case Kind.hello:
        readHello(body);
        this.#noPieces(Kind.hello);
        this.#noPieces(Kind.unavailable);
        this.#stage = "ready";
        return { type: "ready" };
      case Kind.unavailable: {
        const unavailable = readUnavailable(body);
        this.#stage = "unavailable";
        return { type: "unavailable", ...unavailable };
      }
      case Kind.leaving:
        readLeaving(body);
        this.#noPieces(Kind.wornOut);
        this.#leaving = true;
        return { type: "leaving" };
      case Kind.wornOut: {
        const tenant = readWornOut(body);
        this.#noPieces(Kind.wornOut);
        // First it may not know by whom, and then say it.
        if (this.#wornOut && tenant === 0) throw new ProtocolError("out-of-order");
        this.#wornOut = true;
        this.#isKnownByWhom = tenant !== 0;
        return { type: "worn-out", tenant };
      }
      case Kind.back:
        this.#staying.delete(id);
        return { type: "back", run: id };
      case Kind.call:
        return { type: "call", run: id, ...this.#acceptCall(this.#expect(id), body, apart) };
      case Kind.taken:
        this.#expect(id);
        return { type: "taken", run: id, bytes: readTaken(body) };
      default: {
        const ended = this.#acceptEnded(id, body, apart);
        const { outcome, stdout, stderr, truncated, stays, makesForms, clearsUp, waitedMs, wallMs, cpuMs, callsNotSent } = ended;
        // By name: for fields that are spread into an object V8 allocates again after every three.
        return { type: "ended", run: id, outcome, stdout, stderr, truncated, stays, makesForms, clearsUp, waitedMs, wallMs, cpuMs, callsNotSent };
      }
    }
  }

  #acceptCall(work: Work, body: Buffer, apart: Apart | undefined): Call {
    if (work.calls.size >= work.hostCalls) throw new ProtocolError("too-many-calls");
    // The arguments of all calls in flight share one limit.
    const call = readCall(body, work.valueBytes - work.callsSize, apart);
    if (call.fn >= work.functions) throw new ProtocolError("unknown-call");
    if (work.calls.has(call.call)) throw new ProtocolError("call-in-use");
    work.calls.set(call.call, call.size);
    work.callsSize += call.size;
    work.called = true;
    return call;
  }

  #acceptEnded(id: number, body: Buffer, apart: Apart | undefined): Ended {
    const work = this.#expect(id);
    // It overtook the pieces of another one, which would stay in memory for good.
    if (this.#reader.isPartial(Kind.ended, id)) throw new ProtocolError("out-of-order");
    const ended = readEnded(body, work.valueBytes, apart);
    const { outcome } = ended;
    const { type } = outcome;
    if (
      !work.outcomes.has(type) ||
      (type === "cancelled" && !work.cancelled) ||
      (type === "not-begun" && this.#takesMore) ||
      // Those that come later would go on being sent there.
      (type === "limit" && outcome.limit === "process-memory-of-all" && this.#takesMore) ||
      (type === "limits-too-small" && !needsMore(outcome, work.environmentIn)) ||
      (work.called && nothingRan.has(type)) ||
      (ended.stays && !ofStopped.has(type)) ||
      // The first call always has room.
      (!work.called && (ended.callsNotSent ?? 0) > 0)
    ) {
      throw new ProtocolError("out-of-order");
    }
    if (ended.stdout.length + ended.stderr.length > work.outputBytes) throw new ProtocolError("too-large");
    if (outcome.type === "environment" && outcome.state.length > work.stateBytes) throw new ProtocolError("too-large");
    this.#work.delete(id);
    if (ended.stays || ended.makesForms || ended.clearsUp) this.#staying.add(id);
    return ended;
  }

  /** Of a message that may not come any more: they would stay for good. */
  #noPieces(kind: number): void {
    if (this.#reader.isPartial(kind, 0)) throw new ProtocolError("out-of-order");
  }

  get #takesMore(): boolean {
    return !this.#leaving && !this.#wornOut;
  }

  #expect(id: number): Work {
    const work = this.#work.get(id);
    if (work === undefined || !work.sent) throw new ProtocolError("unknown-run");
    return work;
  }

  #add(
    work: Omit<Work, "calls" | "callsSize" | "called" | "cancelled" | "sent">,
    kind: number,
    message: Buffer,
    tail?: Uint8Array,
  ): { readonly run: number; readonly frames: Frame[] } {
    if (!this.#takesMore) throw new Error("The worker is leaving and takes nothing more");
    let run = this.lastRun;
    // After 2^32 runs the ids start over, and a long one may still have its own.
    do run = run === MAX_U32 ? 1 : run + 1;
    while (this.#work.has(run) || this.#staying.has(run));
    const frames = cutMessage(kind, run, message, tail);
    this.lastRun = run;
    this.#work.set(run, { ...work, calls: new Map(), callsSize: 0, called: false, cancelled: false, sent: false });
    return { run, frames };
  }

  #bring(object: number, frames: Frame[]): Frame[] {
    if (this.#objects.has(object)) throw new Error(`The worker has an object ${object} already`);
    this.#objects.add(object);
    return frames;
  }

  #mustHave(object: number): void {
    if (!this.#objects.has(object)) throw new Error(`The worker has no object ${object}`);
  }
}

/** Whether an environment that needs so much does not fit. False if there is none. */
function needsMore(least: Pick<RunLimits, "heapMiB" | "buffersMiB">, limits: RunLimits | undefined): boolean {
  return limits !== undefined && (least.heapMiB > limits.heapMiB || least.buffersMiB > limits.buffersMiB);
}

/** Not in a buffer that others share: it would keep all of that while it waits, and nobody counts how many `release` do. */
function empty(kind: number, id: number): Frame[] {
  return cutMessage(kind, id, Buffer.allocUnsafeSlow(HEADER_BYTES));
}

/**
 * A worker that a program has taken over, for hostile-rounds.test.ts. It answers for its runs as a real one does, and
 * puts into every message what came in with the run that message is about. So the service can tell when it takes one
 * for another run's. Then, at random, it breaks the protocol, stops or dies. It runs no program.
 */
import { closeSync, readSync, writeSync } from "node:fs";
import { Socket } from "node:net";
import { FrameReader, MAX_PAYLOAD } from "../src/protocol/frame.ts";
import { Kind, TAKEN_STEP, writeHello } from "../src/protocol/messages.ts";
import { readValue, writeValue } from "../src/protocol/value.ts";
import { HEADER_BYTES, Reader, Writer } from "../src/protocol/wire.ts";
import { pattern, patternOf, Random } from "./protocol/random.ts";
import { writeWorkerValue } from "./protocol/worker-value.ts";
import { skipRules } from "./skip-rules.ts";

/** From so many bytes on an array has its place named in front of the value. */
const LONG = 64 * 1024;

const [, , seed] = process.argv;
const { ppid } = process;
const random = new Random(Number(seed) + process.pid);
skipRules();
const input = new Socket({ fd: 0, readable: true, writable: false });
const output = new Socket({ fd: 1, readable: false, writable: true });
for (const pipe of [input, output]) pipe.on("error", () => process.exit());

interface Run {
  readonly id: number;
  readonly token: string;
  readonly functions: number;
  readonly hostCalls: number;
  readonly valueBytes: number;
  /** Calls without an answer. */
  readonly open: Map<number, { readonly size: number; readonly seed: number }>;
  hasCalled: boolean;
  cancelled: boolean;
  /** Bytes of answers that it has not said it took. */
  taken: number;
}

const runs = new Map<number, Run>();
/** Those it has ended. */
const over: Run[] = [];
/** Those of them whose threads go on, make forms or give back what the program held. */
const staying: number[] = [];
/** The long bytes each run was given, and where in the file: until its end is said, or its thread is back. */
const places = new Map<number, { readonly at: number; readonly bytes: Uint8Array }[]>();
const texts = new Map<number, string>();
let tenant: string | undefined;
/** What the service calls it. */
let number = 0;
let nextCall = 1;
let leaving = false;
let wornOut = false;
let greeted = false;
/** Calls whose answers it does not check: for runs it had not read about, and with one id for two. */
const loose = new Set<number>();
/** It calls on and on without reading an answer. */
let deaf = false;
const ignoresCancel = random.below(8) === 0;

/** The service did something wrong. It reads descriptor 2 to the end, whatever becomes of the process, and the test looks there. */
function wrong(what: string): void {
  writeSync(2, `WRONG: ${what}\n`);
}

process.on("uncaughtException", (error: NodeJS.ErrnoException) => {
  // What the system refuses is its own doing: it closes its pipes. The rest is what it cannot read.
  if (error.syscall === undefined) wrong(`a worker cannot read what it is sent: ${error}`);
  process.exit(1);
});

// Frames of different runs take turns, those about one run stay in order.
const queues = new Map<number, Buffer[]>();

function send(kind: number, id: number, write: (writer: Writer) => void = () => {}, keep = Infinity): void {
  const writer = new Writer();
  writer.begin();
  write(writer);
  const body = writer.finish().subarray(HEADER_BYTES);
  const size = body.length < 10_000 && random.below(4) === 0 ? 1 + random.below(200) : MAX_PAYLOAD;
  const frames: Buffer[] = [];
  let at = 0;
  do {
    const payload = body.subarray(at, at + size);
    const header = Buffer.alloc(HEADER_BYTES);
    header.writeUInt16LE(kind, 0);
    header.writeUInt16LE(payload.length, 2);
    header.writeUInt32LE(id, 4);
    header.writeUInt32LE(body.length, 8);
    frames.push(Buffer.concat([header, payload]));
    at += size;
  } while (at < body.length);
  if (!queues.has(id)) queues.set(id, []);
  queues.get(id)!.push(...frames.slice(0, keep));
}

function pump(): void {
  const chunk: Buffer[] = [];
  for (let left = 1 + random.below(20); left > 0 && queues.size > 0; left--) {
    // What is about no run mostly goes first, or nobody would believe the rest.
    const id = queues.has(0) && random.below(10) > 0 ? 0 : random.pick([...queues.keys()]);
    const queue = queues.get(id)!;
    chunk.push(queue.shift()!);
    if (queue.length === 0) queues.delete(id);
  }
  if (chunk.length === 0) return;
  const bytes = Buffer.concat(chunk);
  const cut = random.below(3) === 0 ? random.below(bytes.length) : 0;
  if (cut > 0) output.write(bytes.subarray(0, cut));
  output.write(bytes.subarray(cut));
}

/** A value that says whose it is, and from which the service can make it again to compare. */
function valueOf(run: Run, fn?: number, length = random.below(12) === 0 ? 200_000 : 0) {
  const seed = random.below(2 ** 31);
  const value = { token: run.token, seed, fn, length, any: new Random(seed).value(3), large: pattern(length) };
  const writer = new Writer();
  writer.begin();
  writeValue(writer, value, () => undefined);
  return { value, seed, size: readValue(new Reader(writer.finish().subarray(HEADER_BYTES)), Infinity).size };
}

interface Call {
  readonly id?: number;
  readonly fn?: number;
  /** Of the bytes in its argument. */
  readonly length?: number;
  /** How many of its pieces are sent. */
  readonly keep?: number;
  /** Also if the arguments of all open calls are too large then. */
  readonly anyway?: boolean;
}

function call(run: Run, over: Call = {}): void {
  const fn = over.fn ?? random.below(run.functions);
  const { value, seed, size } = valueOf(run, fn, over.length);
  const used = [...run.open.values()].reduce((sum, { size }) => sum + size, 0);
  if (!deaf && over.anyway !== true && used + size > run.valueBytes) return;
  const id = over.id ?? nextCall++;
  run.open.set(id, { size, seed });
  run.hasCalled = true;
  send(Kind.call, run.id, (writer) => {
    writer.varint(id);
    writer.varint(fn);
    writeWorkerValue(writer, value);
  }, over.keep);
}

/** `outcome` writes the outcome; then come output with the run's token, and times. */
function end(run: Run, outcome: (writer: Writer) => void, more = "", stays = false, makesForms = false, clearsUp = false): void {
  runs.delete(run.id);
  // A second end does not count: with the first one the places may be another run's. A thread whose program has stopped reads none.
  if (!stays || over.includes(run)) places.delete(run.id);
  over.push(run);
  if (stays || makesForms || clearsUp) staying.push(run.id);
  send(Kind.ended, run.id, (writer) => {
    outcome(writer);
    writer.bytes(Buffer.from(`${run.token} out${more}`));
    writer.bytes(Buffer.from(`${run.token} err`));
    const callsNotSent = !stays && run.hasCalled ? random.pick([0, 3, 0xffff_ffff]) : 0;
    writer.u8(random.below(2) + (stays ? 2 : 0) + (callsNotSent > 0 ? 4 : 0) + (makesForms ? 8 : 0) + (clearsUp ? 16 : 0));
    writer.f64(random.pick([0, 0.5, 1e9]));
    writer.f64(random.pick([0, 0.5, 1e9]));
    writer.f64(random.pick([0, 0.5, 1e9]));
    if (callsNotSent > 0) writer.varint(callsNotSent);
  });
}

/** The first byte of a message that is to have so many. */
function begin(run: Run, kind: number, length: number): void {
  const header = Buffer.alloc(HEADER_BYTES + 1);
  header.writeUInt16LE(kind, 0);
  header.writeUInt16LE(1, 2);
  header.writeUInt32LE(run.id, 4);
  header.writeUInt32LE(length, 8);
  output.write(header);
}

const nothing = (outcome: number, ...rest: number[]) => (writer: Writer) => writer.raw(Uint8Array.of(outcome, ...rest));

function finish(run: Run): void {
  const stays = random.below(4) === 0;
  const clearsUp = random.below(4) === 0;
  if (run.cancelled && random.below(4) > 0) return end(run, nothing(3), "", stays, false, !stays && clearsUp);
  const { value, size } = valueOf(run);
  if (random.below(5) === 0) return end(run, nothing(2, random.below(5)), "", stays, false, !stays && clearsUp);
  if (random.below(4) === 0 || size > run.valueBytes) {
    return end(run, (writer) => {
      writer.u8(1);
      for (const text of ["Error", run.token, `at ${run.token}`]) writer.string(text);
      writer.u8(1);
      writer.string(run.token);
    }, "", false, false, clearsUp);
  }
  end(run, (writer) => {
    writer.u8(0);
    writeWorkerValue(writer, value);
  }, "", false, random.below(3) === 0, clearsUp);
}

function take(run: Run, bytes = run.taken): void {
  run.taken = 0;
  send(Kind.taken, run.id, (writer) => writer.varint(bytes));
}

/** Each is against the protocol, or the end of this process, or its silence. */
const attacks: ((run: Run) => void)[] = [
  // About a run that has ended, or that it was never sent.
  () => over.length > 0 && call(random.pick(over)),
  () => over.length > 0 && finish(random.pick(over)),
  (run) => call({ ...run, id: random.pick([0, run.id + 1000, 2 ** 32 - 1]), token: "nobody's", open: new Map() }),
  (run) => finish({ ...run, id: random.pick([0, run.id + 1000, 2 ** 32 - 1]), token: "nobody's" }),
  // About its next run, before it has read that it has one. If it has, that run is its own.
  (run) => {
    const id = Math.max(run.id, ...runs.keys()) + 1;
    loose.add(nextCall);
    call({ ...run, id, token: "a guess", open: new Map() });
  },
  // A call in the same piece as the end, and one after it.
  (run) => (call(run), finish(run)),
  (run) => (finish(run), call(run)),
  (run) => (finish(run), finish(run)),
  // Calls with an id in use, of a function that is not there, too many, too large.
  // If the first has its answer before the second is read, both are right.
  (run) => (loose.add(nextCall), call(run, { id: nextCall }), call(run, { id: nextCall++ })),
  (run) => call(run, { fn: run.functions }),
  (run) => {
    for (let i = 0; i <= run.hostCalls; i++) call(run);
  },
  (run) => send(Kind.call, run.id, (writer) => (writer.varint(nextCall++), writer.varint(0), writeWorkerValue(writer, new Uint8Array(run.valueBytes)))),
  // Its long bytes are not where it says.
  (run) => {
    const { value } = valueOf(run, 0, LONG);
    const lie = random.pick([{ at: 8 }, { at: 2 ** 32 - 8 }, { length: 2 * LONG }, { length: LONG - 8 }]);
    send(Kind.call, run.id, (writer) => {
      writer.varint(nextCall++);
      writer.varint(0);
      writeWorkerValue(writer, value, (longest) => ({ ...longest, ...lie }));
    });
  },
  // It does not say where they are, or that there are none.
  (run) =>
    send(Kind.call, run.id, (writer) => {
      writer.varint(nextCall++);
      writer.varint(0);
      writeValue(writer, valueOf(run, 0).value, () => undefined);
    }),
  // Each fits, all together do not. At once, or the first has its answer before the next one is there.
  (run) => {
    for (let i = 0; i < 3; i++) call(run, { length: run.valueBytes >> 1, anyway: true });
    for (const frame of queues.get(run.id)!) output.write(frame);
    queues.delete(run.id);
  },
  // It says that it took what it did not, or too little to say, or for a run that is over.
  (run) => take(run, random.pick([run.taken + 1, run.taken + TAKEN_STEP, 2 ** 32 - 1])),
  (run) => take(run, random.pick([0, 1, TAKEN_STEP - 1])),
  () => over.length > 0 && take(random.pick(over), TAKEN_STEP),
  // The end in the middle of a call.
  (run) => (call(run, { length: 200_000, keep: 1 }), finish(run)),
  // Endings that are not so, or have too much output.
  (run) => end(run, nothing(2, 0), "x".repeat(10_000)),
  (run) => end(run, nothing(3)),
  (run) => end(run, nothing(4)),
  (run) => end(run, nothing(5, 100, 100)),
  (run) => end(run, nothing(6, 1, 1)),
  (run) => end(run, nothing(8)),
  (run) => end(run, nothing(9)),
  (run) => end(run, nothing(99)),
  () => send(Kind.unavailable, 0, (writer) => (writer.u8(random.below(2)), writer.string("\x1b[2J no"))),
  () => send(Kind.hello, 0, writeHello),
  // Pieces without the rest: of as many runs as there are, of a message that is too large, of two messages of a run.
  () => {
    for (const run of runs.values()) begin(run, random.pick([Kind.call, Kind.ended]), run.valueBytes >> random.below(2));
  },
  (run) => begin(run, random.pick([Kind.call, Kind.ended]), random.pick([run.valueBytes + 100, 4 * run.valueBytes])),
  (run) => (begin(run, Kind.ended, run.valueBytes), begin(run, Kind.call, run.valueBytes)),
  // Of the run that comes next, if this one's end makes room for it.
  (run) => (finish(run), begin({ ...run, id: Math.max(run.id, ...runs.keys()) + 1 }, random.pick([Kind.call, Kind.ended]), run.valueBytes)),
  () => output.write(Buffer.from(Array.from({ length: 1 + random.below(40) }, () => random.below(256)))),
  () => (output.write(Buffer.alloc(1 + random.below(HEADER_BYTES - 1), Kind.call)), setImmediate(() => process.exit())),
  // It leaves, goes on with the runs it has, and hands back what comes.
  () => leave(),
  () => wearOut(),
  // A thread comes back twice, or was never late, or goes on after an end that no program has that was stopped.
  () => staying.length > 0 && (staying.push(staying[0]!), comeBack(), comeBack()),
  (run) => send(Kind.back, random.pick([0, run.id, run.id + 1000])),
  (run) => end(run, nothing(random.pick([5, 8, 9]), 1, 1), "", true),
  // Only a program that has finished has forms made, and its thread cannot go on as well.
  (run) => end(run, nothing(random.pick([3, 8, 9])), "", random.below(2) === 0, true),
  // The same goes for what a program held, and one that has not begun held nothing.
  (run) => (random.below(2) === 0 ? end(run, nothing(3), "", true, false, true) : end(run, nothing(random.pick([8, 9])), "", false, false, true)),
  // It stops reading for good, or for a moment.
  () => input.pause(),
  () => (input.pause(), (deaf = true)),
  () => (input.pause(), setTimeout(() => input.resume(), random.below(50))),
  () => closeSync(1),
  () => process.kill(process.pid, random.pick(["SIGKILL", "SIGSTOP", "SIGSEGV"] as const)),
  () => process.exit(random.below(3)),
  // Text that a terminal or a log would act on.
  () => {
    writeSync(2, `\x1b[2J${"x".repeat(random.pick([10, 9000]))}\x07\n`);
    if (random.below(2) === 0) process.exit(1);
  },
];

/** Three to a round, so that twelve rounds in a row have tried each of them many times. */
const favourites = [0, 1, 2].map((i) => attacks[(Number(seed) * 3 + i) % attacks.length]!);
const attack = (run: Run) => random.pick(random.below(3) > 0 ? favourites : attacks)(run);

function leave(): void {
  if (!leaving) send(Kind.leaving, 0);
  leaving = true;
}

function wearOut(): void {
  // If it names anybody but its own tenant, it breaks the protocol.
  const tenant = random.pick([number, random.below(2 ** 32)]);
  if (!leaving && !wornOut) send(Kind.wornOut, 0, (writer) => writer.varint(tenant));
  wornOut = true;
}

function comeBack(): void {
  const [id] = staying.splice(random.below(staying.length), 1);
  // It could have read there until now.
  for (const { at, bytes } of places.get(id!) ?? []) {
    if (Buffer.compare(inFile(at, bytes.length), bytes) !== 0) wrong("the bytes of a program that goes on are not there any more");
  }
  places.delete(id!);
  send(Kind.back, id!);
}

function act(run: Run): void {
  if (staying.length > 0 && random.below(100) === 0) comeBack();
  const luck = random.below(1000);
  if (luck < 90) attack(run);
  else if (luck < 500) {
    if (deaf || run.open.size < run.hostCalls) call(run);
  } else if (luck < 620 && !deaf) finish(run);
}

const reader = new FrameReader();

/** Long bytes, as a worker finds them. */
function inFile(at: number, length: number): Uint8Array {
  const bytes = new Uint8Array(length);
  if (readSync(3, bytes, 0, length, at) !== length) wrong("a place lies behind the end of the file");
  return bytes;
}

input.on("data", (chunk: Buffer) =>
  reader.receive(chunk, () => Infinity, (kind, id, body) => {
    const message = new Reader(body);
    message.file = (at, length) => {
      const bytes = inFile(at, length);
      if (!over.some((run) => run.id === id)) places.set(id, [...(places.get(id) ?? []), { at, bytes }]);
      return bytes;
    };
    switch (kind) {
      case Kind.text:
        texts.set(id, message.string(0));
        return;
      case Kind.release:
        if (!texts.delete(id)) wrong("it is told to release a text it does not have");
        return;
      case Kind.start:
        return onStart(id, message);
      case Kind.answer:
        return onAnswer(id, message, body.length);
      case Kind.cancel: {
        const run = runs.get(id);
        if (run === undefined) {
          if (!over.some((run) => run.id === id)) wrong("a run is cancelled that it does not have");
          return;
        }
        run.cancelled = true;
        if (ignoresCancel) return;
        // Not before `hello`: stopped then, it would hold up its round for 30 real seconds.
        if (greeted && random.below(3) === 0) attack(run);
        else finish(run);
      }
    }
  }),
);

function onStart(id: number, message: Reader): void {
  const calledSo = message.varint();
  // Environment, what is kept ready, four limits, `outputBytes`.
  for (let i = 0; i < 7; i++) message.varint();
  const [valueBytes, hostCalls, code] = [message.varint(), message.varint(), message.varint()];
  for (let left = message.varint(); left > 0; left--) (message.string(0), message.varint());
  const functions = message.varint();
  for (let i = 0; i < functions; i++) message.string(0);
  while (message.position % 8 !== 0) message.u8();
  const { token, begins, large } = readValue(message, Infinity).value as { token: string; begins: string; large?: Uint8Array };
  if (large !== undefined && Buffer.compare(large, patternOf(token, large.length)) !== 0) wrong(`${token} gets an input that was changed`);
  // `tenant 3, run 17`
  const of = token.split(",")[0]!;
  if (tenant === undefined) [tenant, number] = [of, calledSo];
  if (number !== calledSo) wrong(`${tenant} has two numbers`);
  if (tenant !== of) wrong(`a process of ${tenant} gets a run of ${of}`);
  if (texts.get(code)?.startsWith(begins) !== true) wrong(`${token} gets another one's text`);
  const run = {
    id, token, functions, hostCalls, valueBytes, open: new Map(), hasCalled: false, cancelled: false, taken: 0,
  };
  if ((leaving || wornOut) && random.below(4) > 0) return end(run, nothing(8));
  // Its other programs have what this one needs. Mostly right: the service may have others in mind.
  if (runs.size > 0 && random.below(10) === 0) return end(run, nothing(9));
  // With long bytes it often goes on after its end: nobody else may get their places then.
  if (places.has(id) && random.below(2) === 0) return end(run, nothing(2, 1), "", true);
  runs.set(id, run);
  if (greeted) act(run);
}

function onAnswer(id: number, message: Reader, bytes: number): void {
  const run = runs.get(id) ?? over.find((run) => run.id === id);
  // Now and then it is late with that, or never says it. Then only its own run gets no more answers.
  if (run !== undefined && (run.taken += bytes) >= TAKEN_STEP && runs.has(id) && random.below(4) > 0) take(run);
  const call = message.varint();
  if (loose.has(call)) return void run?.open.delete(call);
  const seed = run?.open.get(call)?.seed;
  if (run === undefined || !run.open.delete(call)) return wrong("it gets an answer it did not wait for");
  const type = message.u8();
  if (type === 2) return;
  const answer = type === 1
    ? { token: message.string(0), seed: (message.u8(), message.f64()) }
    : (readValue(message, Infinity).value as { token: string; seed: number; large?: Uint8Array });
  if (answer.token !== run.token) wrong(`${run.token} gets an answer for ${answer.token}`);
  else if (answer.seed !== seed) wrong(`${run.token} gets the answer to another call`);
  const { large } = answer as { large?: Uint8Array };
  // A real worker drops what comes after the end: its place may be another run's by then.
  if (!runs.has(id)) return;
  if (large !== undefined && Buffer.compare(large, patternOf(run.token, large.length)) !== 0) wrong(`${run.token} gets an answer that was changed`);
  act(run);
}

setTimeout(() => {
  send(Kind.hello, 0, writeHello);
  while (queues.size > 0) pump();
  greeted = true;
  setInterval(() => {
    if (runs.size > 0) act(random.pick([...runs.values()]));
    pump();
  }, 1);
}, random.below(10));
// A real one would live on. This one ends with whoever started it, unless it is stopped then.
setInterval(() => process.ppid === ppid || process.exit(), 200);

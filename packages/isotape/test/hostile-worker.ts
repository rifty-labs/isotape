/**
 * A worker that a program has taken over, for hostile-rounds.test.ts. It answers for its runs as a real one does, and
 * puts into every message what came in with the run that message is about. So the service can tell when it takes one
 * for another run's. Then, at random, it breaks the protocol, stops or dies. It runs no program.
 */
import { appendFileSync, closeSync, writeSync } from "node:fs";
import { Socket } from "node:net";
import { FrameReader, MAX_PAYLOAD } from "../src/protocol/frame.ts";
import { Kind, writeHello } from "../src/protocol/messages.ts";
import { readValue, writeValue } from "../src/protocol/value.ts";
import { HEADER_BYTES, Reader, Writer } from "../src/protocol/wire.ts";
import { Random } from "./protocol/random.ts";

const [, , service, seed, notes] = process.argv;
const random = new Random(Number(seed) + process.pid);
const input = new Socket({ fd: 0, readable: true, writable: false });
const output = new Socket({ fd: 1, readable: false, writable: true });
for (const pipe of [input, output]) pipe.on("error", () => process.exit());

interface Run {
  readonly id: number;
  readonly token: string;
  readonly functions: number;
  readonly hostCalls: number;
  readonly valueBytes: number;
  /** Calls without an answer, with the size of their argument. */
  readonly open: Map<number, number>;
  called: boolean;
  cancelled: boolean;
}

const runs = new Map<number, Run>();
/** Those it has ended. */
const over: Run[] = [];
const texts = new Map<number, string>();
let tenant: string | undefined;
let nextCall = 1;
let leaving = false;
let greeted = false;
/** Calls whose answers it does not check: for runs it had not read about, and with one id for two. */
const loose = new Set<number>();
/** It calls on and on without reading an answer. */
let deaf = false;
const ignoresCancel = random.below(8) === 0;

/** The service did something wrong. Nobody may read what this process says any more, so it goes to a file. */
function wrong(what: string): void {
  appendFileSync(notes!, `${what}\n`);
}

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
function valueOf(run: Run | undefined): { readonly value: unknown; readonly size: number } {
  const seed = random.below(2 ** 31);
  const large = random.below(12) === 0 ? new Uint8Array(200_000).fill(seed % 256) : undefined;
  const value = { token: run?.token ?? "nobody's", seed, any: new Random(seed).value(3), large };
  const writer = new Writer();
  writer.begin();
  writeValue(writer, value, () => undefined);
  return { value, size: readValue(new Reader(writer.finish().subarray(HEADER_BYTES)), Infinity).size };
}

const write = (writer: Writer, value: unknown) => writeValue(writer, value, () => undefined);

function call(run: Run, over: { readonly id?: number; readonly fn?: number; readonly keep?: number } = {}): void {
  const { value, size } = valueOf(run);
  const used = [...run.open.values()].reduce((sum, size) => sum + size, 0);
  if (!deaf && used + size > run.valueBytes) return;
  const id = over.id ?? nextCall++;
  run.open.set(id, size);
  run.called = true;
  send(Kind.call, run.id, (writer) => {
    writer.varint(id);
    writer.varint(over.fn ?? random.below(run.functions));
    write(writer, value);
  }, over.keep);
}

/** `outcome` writes the outcome; then come output with the run's token, and times. */
function end(run: Run, outcome: (writer: Writer) => void, keep?: number): void {
  runs.delete(run.id);
  over.push(run);
  send(Kind.ended, run.id, (writer) => {
    outcome(writer);
    writer.bytes(Buffer.from(`${run.token} out`));
    writer.bytes(Buffer.from(`${run.token} err`));
    writer.u8(random.below(2));
    writer.f64(random.pick([0, 0.5, 1e9]));
    writer.f64(random.pick([0, 0.5, 1e9]));
  }, keep);
}

const nothing = (outcome: number, ...rest: number[]) => (writer: Writer) => writer.raw(Uint8Array.of(outcome, ...rest));

function finish(run: Run): void {
  if (run.cancelled && random.below(4) > 0) return end(run, nothing(3));
  const { value, size } = valueOf(run);
  if (random.below(5) === 0) return end(run, nothing(2, random.below(4)));
  if (random.below(4) === 0 || size > run.valueBytes) {
    return end(run, (writer) => {
      writer.u8(1);
      for (const text of ["Error", run.token, `at ${run.token}`]) writer.string(text);
      writer.u8(1);
      writer.string(run.token);
    });
  }
  end(run, (writer) => {
    writer.u8(0);
    write(writer, value);
  });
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
  (run) => send(Kind.call, run.id, (writer) => (writer.varint(nextCall++), writer.varint(0), write(writer, new Uint8Array(run.valueBytes)))),
  // Endings that are not so.
  (run) => end(run, nothing(3)),
  (run) => end(run, nothing(4)),
  (run) => end(run, nothing(5, 100, 100)),
  (run) => end(run, nothing(6, 1, 1)),
  (run) => end(run, nothing(8)),
  (run) => end(run, nothing(99)),
  () => send(Kind.unavailable, 0, (writer) => (writer.u8(random.below(2)), writer.string("\x1b[2J no"))),
  () => send(Kind.hello, 0, writeHello),
  // Pieces without the rest, of as many runs as there are.
  () => {
    for (const run of runs.values()) {
      const size = random.pick([run.valueBytes, run.valueBytes >> 1]);
      const header = Buffer.alloc(HEADER_BYTES + 1);
      header.writeUInt16LE(random.pick([Kind.call, Kind.ended]), 0);
      header.writeUInt16LE(1, 2);
      header.writeUInt32LE(run.id, 4);
      header.writeUInt32LE(size, 8);
      output.write(header);
    }
  },
  () => output.write(Buffer.from(Array.from({ length: 1 + random.below(40) }, () => random.below(256)))),
  () => (output.write(Buffer.alloc(1 + random.below(HEADER_BYTES - 1), Kind.call)), setImmediate(() => process.exit())),
  // It leaves, goes on with the runs it has, and hands back what comes.
  () => leave(),
  () => leave(),
  // It stops reading for good, or for a moment.
  () => input.pause(),
  () => (input.pause(), (deaf = true)),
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

function act(run: Run): void {
  const luck = random.below(1000);
  if (luck < 90) attack(run);
  else if (luck < 500) {
    if (deaf || run.open.size < run.hostCalls) call(run);
  } else if (luck < 620 && !deaf) finish(run);
}

const reader = new FrameReader();
input.on("data", (chunk: Buffer) =>
  reader.receive(chunk, () => Infinity, (kind, id, body) => {
    const message = new Reader(body);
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
        return onAnswer(id, message);
      case Kind.cancel: {
        const run = runs.get(id);
        if (run === undefined) {
          if (!over.some((run) => run.id === id)) wrong("a run is cancelled that it does not have");
          return;
        }
        run.cancelled = true;
        if (!ignoresCancel) finish(run);
      }
    }
  }),
);

function onStart(id: number, message: Reader): void {
  // Tenant, environment, four limits, `outputBytes`.
  for (let i = 0; i < 7; i++) message.varint();
  const [valueBytes, hostCalls, code] = [message.varint(), message.varint(), message.varint()];
  for (let left = message.varint(); left > 0; left--) (message.string(0), message.varint());
  const functions = message.varint();
  for (let i = 0; i < functions; i++) message.string(0);
  if (message.position % 2 === 1) message.u8();
  const { token } = readValue(message, Infinity).value as { token: string };
  // `tenant 3, run 17`
  const of = token.split(",")[0]!;
  tenant ??= of;
  if (tenant !== of) wrong(`a process of ${tenant} gets a run of ${of}`);
  if (texts.get(code)?.includes(of) !== true) wrong(`a run of ${of} gets another one's text`);
  const run = { id, token, functions, hostCalls, valueBytes, open: new Map(), called: false, cancelled: false };
  if (leaving && random.below(4) > 0) return end(run, nothing(8));
  runs.set(id, run);
  if (greeted) act(run);
}

function onAnswer(id: number, message: Reader): void {
  const run = runs.get(id) ?? over.find((run) => run.id === id);
  const call = message.varint();
  if (loose.has(call)) return void run?.open.delete(call);
  if (run === undefined || !run.open.delete(call)) return wrong("it gets an answer it did not wait for");
  const type = message.u8();
  if (type === 2) return;
  const token = type === 1 ? message.string(0) : (readValue(message, Infinity).value as { token: string }).token;
  if (token !== run.token) wrong(`${run.token} gets an answer for ${token}`);
  if (runs.has(id)) act(run);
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
// A real one would live on. This one ends with its test, also when that is killed.
setInterval(() => process.ppid === Number(service) || process.exit(), 200);

/**
 * The service: a Node process that runs other people's programs with one candidate. It reads commands from stdin, one
 * JSON a line, and answers each with one line. All times are taken here, where the caller of a program is.
 *
 * `node service.ts CANDIDATE`
 */
import { deepStrictEqual } from "node:assert/strict";
import { randomInt } from "node:crypto";
import { performance } from "node:perf_hooks";
import { createInterface } from "node:readline";
import { setTimeout as sleep } from "node:timers/promises";
import type { Candidate, HostFunction, Job } from "./candidate.ts";
import { byteAt, type Bytes, type CROWDS, type GREEDY, SMALL, TIME_IS_UP, WAITING, type Work } from "./work.ts";

/** What the harness asks for. */
export type Command =
  /** Gives what the program gave. */
  | { readonly once: Work }
  /** `warmUpMs`: one tenant's programs run for so long first. Then so many without a clock, and then with one. */
  | {
      readonly speed: Work;
      readonly newTenant: boolean;
      readonly pauseMs: number;
      readonly warmUp: number;
      readonly warmUpMs: number;
      readonly samples: number;
      /** So many in any case, and the others only while `samplesMs` have not passed. */
      readonly atLeast: number;
      readonly samplesMs: number;
    }
  | { readonly crowd: (typeof CROWDS)[number]; readonly warmUpMs: number }
  | { readonly greedy: typeof GREEDY; readonly warmUpMs: number }
  /**
   * Starts so many programs, each of another tenant, that wait. `again`: of the tenant that came last. Answers when all of them do, or no more come to it, and
   * `settleMs` have passed. `program` instead of `WAITING`.
   */
  | { readonly hold: number; readonly again?: true; readonly program?: Work; readonly settleMs: number }
  /** Lets them end. */
  | { readonly release: true; readonly settleMs: number }
  | { readonly attack: Work };

/** Of a series of programs, in milliseconds. */
export interface Times {
  readonly each: readonly number[];
  /** How long the event loop was at work, for each program. A service in Java has no event loop. */
  readonly busy?: readonly number[];
  /** The longest time it did nothing else, in a series of its own. */
  readonly stop?: number;
  /** What took place once before all programs: `prepare` or `keep`. */
  readonly once?: number;
  /** On lines with an environment or ready bytes: the first program that this service ran at all. */
  readonly cold?: number;
}
export interface CrowdTimes {
  readonly each: readonly number[];
  readonly elapsed: number;
  readonly busy?: number;
  readonly stop?: number;
}
export interface GreedyTimes {
  readonly alone: readonly number[];
  readonly beside: readonly number[];
  /** Programs of `beside` that the candidate did not take at first. */
  readonly refused: number;
  /** Endless loops that it did not take, and that were in nobody's way. */
  readonly loopsRefused: number;
}
export interface AttackResult {
  /** The candidate's words, or `undefined`: it had not ended after `PATIENCE_MS`. */
  readonly program: { readonly value: unknown } | { readonly failed: string } | undefined;
  readonly neighbour: string;
  readonly next: string;
  /** The event loop stood still for more than a second. */
  readonly stoodStill: boolean;
}
/** So many of the programs have asked the service for what they wait for. */
export interface Held {
  readonly waiting: number;
}
export interface Given {
  readonly value: unknown;
  /** When this service had its own code, and nothing of the candidate yet. Milliseconds since 1970. */
  readonly up: number;
}
export type Answer = Given | Times | CrowdTimes | GreedyTimes | AttackResult | Held | { readonly done: true };

/** So long after its limit a program is said not to end. */
const PATIENCE_MS = 10_000;
/**
 * So much longer the neighbour's program runs. A process that is damaged may end later than the program that did it:
 * isotape's does after 15 seconds at the latest, with everything that still runs in it.
 */
const AFTERWARDS_MS = 17_000;

const up = performance.timeOrigin + performance.now();
const { open } = (await import(`./candidates/${process.argv[2]}.ts`)) as { open(): Candidate | Promise<Candidate> };
const candidate = await open();

const isBytes = (input: unknown): input is Bytes => typeof input === "object" && input !== null && "bytes" in input;
const bytesOf = ({ bytes }: Bytes) => {
  const all = new Uint8Array(bytes);
  for (let i = 0; i < bytes; i++) all[i] = byteAt(i);
  return all;
};

let waiting = 0;
let onWaiting = () => {};
let release = () => {};
let released = new Promise<void>((resolve) => (release = resolve));

const HOST: Readonly<Record<string, HostFunction>> = {
  next: async (value) => (value as number) + 1,
  wait: async () => {
    waiting++;
    onWaiting();
    await released;
    return null;
  },
};

/** What the candidate keeps for all programs of a kind, and what making that took. */
interface Once {
  readonly prepared?: unknown;
  readonly kept?: unknown;
  readonly ms?: number;
}
async function once({ prepared: text, used, input }: Work): Promise<Once> {
  const bytes = isBytes(input) && input.ready && candidate.keep ? bytesOf(input) : undefined;
  const started = performance.now();
  if (text !== undefined) return { prepared: await candidate.prepare(text, used), ms: performance.now() - started };
  if (bytes !== undefined) return { kept: await candidate.keep!(bytes), ms: performance.now() - started };
  return {};
}

const jobOf = (work: Work, tenant: string, { prepared, kept }: Once = {}): Job => ({
  tenant,
  program: work.program,
  input: kept !== undefined ? undefined : isBytes(work.input) ? bytesOf(work.input) : work.input,
  host: Object.fromEntries(work.host.map((name) => [name, HOST[name]!])),
  prepared,
  kept,
  timeMs: work.timeMs,
});

/** The next run of a work: what differs from the last one, and the result that it has to give. */
function turn({ program, expected, changes }: Work): [{ readonly program: string }, unknown] {
  if (!changes) return [{ program }, expected];
  const number = randomInt(2 ** 47);
  return [{ program: program.replace("TURN", String(number)) }, [number, expected]];
}

/** Milliseconds up to the result. It is checked, and what the run left is put away, once the clock has stopped. */
async function time(job: Job, expected: unknown, started = performance.now()): Promise<number> {
  const { value, after } = await candidate.run(job);
  const elapsed = performance.now() - started;
  after?.();
  // An object of another context has another prototype. The copy is one of this service.
  deepStrictEqual(structuredClone(value), expected);
  return elapsed;
}

/** The longest time the event loop had for nothing else while `work` went on. */
async function longestStop(work: () => Promise<unknown>): Promise<number> {
  const EVERY = 1;
  let longest = 0;
  let last = performance.now();
  const look = () => {
    const now = performance.now();
    longest = Math.max(longest, now - last - EVERY);
    last = now;
  };
  const timer = setInterval(look, EVERY);
  // The timer has to have come once before, or a stop at the very start would not be seen.
  await sleep(5);
  longest = 0;
  last = performance.now();
  await work();
  look();
  clearInterval(timer);
  return longest;
}

/**
 * Programs reach a service one by one, each with an event of its own. Without this a candidate that never leaves the
 * service's thread would run a whole series as one long stop.
 */
const nextEvent = () => new Promise((resolve) => setImmediate(resolve));

/** Where others run, too: the time counts from when the program is wanted, with the wait for its event. */
async function timeAmongOthers(job: Job, expected: unknown): Promise<number> {
  const wanted = performance.now();
  await nextEvent();
  return time(job, expected, wanted);
}

let tenants = 0;

/** An engine and a service get faster while they run. In every line they have run for a while. */
async function warm(run: () => Promise<unknown>, ms: number): Promise<void> {
  for (const begun = performance.now(); performance.now() - begun < ms; await sleep(1)) await run();
}

async function speed(command: Extract<Command, { speed: Work }>): Promise<Answer> {
  const { speed: work, newTenant, pauseMs, warmUp, warmUpMs, samples, atLeast, samplesMs } = command;
  const made = await once(work);
  const job = jobOf(work, "tenant", made);
  const run = (tenant: string) => {
    const [mine, expected] = turn(work);
    return time({ ...job, ...mine, tenant }, expected);
  };
  const next = () => run(newTenant ? `tenant-${++tenants}` : job.tenant);
  const isReady = work.prepared !== undefined || (isBytes(work.input) && work.input.ready);
  const cold = isReady ? await run(job.tenant) : undefined;
  await warm(() => run(job.tenant), warmUpMs);
  for (let i = 0; i < warmUp; i++) {
    await next();
    await sleep(pauseMs);
  }

  const each: number[] = [];
  const busy: number[] = [];
  const begun = performance.now();
  for (let i = 0; i < samples && (i < atLeast || performance.now() - begun < samplesMs); i++) {
    const before = performance.eventLoopUtilization();
    each.push(await next());
    // What a candidate does right after the result belongs to it, too.
    await sleep(pauseMs);
    busy.push(performance.eventLoopUtilization(before).active);
  }
  const stop = await longestStop(async () => {
    for (let i = 0; i < Math.min(samples, pauseMs > 1 ? 2 : 10); i++) {
      await next();
      await (pauseMs > 1 ? sleep(pauseMs) : nextEvent());
    }
  });
  return { each, busy, stop, ...(made.ms !== undefined && { once: made.ms }), ...(cold !== undefined && { cold }) };
}

/** `atOnce` callers, each of which starts the next program as soon as it has a result. */
async function crowd({ tenants, atOnce, rounds }: (typeof CROWDS)[number], warmUpMs: number): Promise<CrowdTimes> {
  const jobs = Array.from({ length: tenants }, (_, i) => jobOf(SMALL, `tenant-${i}`));
  const round = async (programs: number) => {
    const each: number[] = [];
    let started = 0;
    const caller = async () => {
      while (started < programs) each.push(await timeAmongOthers(jobs[started++ % tenants]!, SMALL.expected));
    };
    await Promise.all(Array.from({ length: atOnce }, caller));
    return each;
  };
  await warm(() => time(jobs[0]!, SMALL.expected), warmUpMs);
  await round(tenants);
  const before = performance.eventLoopUtilization();
  const started = performance.now();
  const each = await round(tenants * rounds);
  const elapsed = performance.now() - started;
  const busy = performance.eventLoopUtilization(before).active / each.length;
  const stop = await longestStop(() => round(tenants * 2));
  return { each, elapsed, busy, stop };
}

/**
 * The candidate had no room for the program. `run` takes 32 at once by default, or fewer if memory is short, and refuses
 * more. secure-exec fails one that has waited 31 seconds for something inside, and has no option for that.
 */
const isRefusal = (error: unknown) =>
  (error as { code?: unknown }).code === "RUN_CONCURRENCY_LIMIT" || String(error).includes("ERR_AGENTOS_BRIDGE_CALL_TIMEOUT");

async function greedy({ programs, work, neighbour }: typeof GREEDY, warmUpMs: number): Promise<GreedyTimes> {
  const job = jobOf(SMALL, "neighbour");
  let refused = 0;
  const run = async () => {
    const wanted = performance.now();
    for (let first = true; ; first = false) {
      await nextEvent();
      try {
        return await time(job, SMALL.expected, wanted);
      } catch (error) {
        // What a service then does is up to it. This one tries again. The other tenant's are not started again.
        if (!isRefusal(error)) throw error;
        if (first) refused++;
        await sleep(10);
      }
    }
  };
  await warm(() => time(job, SMALL.expected), warmUpMs);
  for (let i = 0; i < 20; i++) await run();
  const alone: number[] = [];
  for (let i = 0; i < neighbour; i++) alone.push(await run());
  refused = 0;

  let left = programs;
  let loopsRefused = 0;
  // One that ends in another way would not be in anybody's way so long. It ends the service, loudly.
  const loop = async () => {
    const how = await candidate.run(jobOf(work, "greedy")).then(
      () => "it came to its end",
      (error) => (isRefusal(error) ? "refused" : said(error)),
    );
    if (how === "refused") loopsRefused++;
    else if (!TIME_IS_UP.test(how)) throw new Error(`an endless loop did not end by its time limit, but: ${how}`);
    left--;
  };
  const start = async () => {
    for (let i = 0; i < programs; i++) {
      await nextEvent();
      void loop();
    }
  };
  const beside: number[] = [];
  const stop = await longestStop(async () => {
    // The neighbour is at work when the others begin.
    const first = run();
    void start();
    beside.push(await first);
    while (left > 0) beside.push(await run());
  });
  // The neighbour always has a program that waits, so one of them waited through the longest stop.
  const slowest = Math.max(...beside);
  if (stop > work.timeMs / 2 && slowest < stop / 2) {
    throw new Error(`the event loop stood still for ${stop} ms, and the neighbour's slowest program took ${slowest} ms`);
  }
  return { alone, beside, refused, loopsRefused };
}

/**
 * After so long without another call, no more of them are expected. The first one may take longer, where each program
 * runs much code before it. Not the others: secure-exec fails a call that has waited 31 seconds for its turn.
 */
const NO_MORE_MS = 10_000;
const NONE_AT_ALL_MS = 120_000;

let tenantsHeld = 0;

/** For the programs that wait. Made for the first of them, and the same for all after that. */
let heldOnce: Once | undefined;

/** Each time with tenants that have not been there, or once more with the last one. */
async function hold(count: number, settleMs: number, program: Work = WAITING, again = false): Promise<Answer> {
  heldOnce ??= await once(program);
  // The first tenant, so that what a candidate has only once is not counted as one tenant's.
  for (let i = 0; i < 3; i++) await time(jobOf(SMALL, "tenant", heldOnce), SMALL.expected);
  waiting = 0;
  let last = performance.now();
  onWaiting = () => (last = performance.now());
  if (again) tenantsHeld--;
  const mine = Array.from({ length: count }, () => time(jobOf(program, `held-${tenantsHeld++}`, heldOnce), program.expected));
  held.push(...mine);
  // A candidate can let fewer calls than these be on their way at once. Then no more of them come.
  const arriving = async () => {
    while (waiting < count && performance.now() - last < (waiting === 0 ? NONE_AT_ALL_MS : NO_MORE_MS)) await sleep(20);
  };
  // One that has ended already has failed, and says why. Raced once: each race leaves something behind until they end.
  await Promise.race([Promise.all(mine), arriving()]);
  await sleep(settleMs);
  globalThis.gc?.();
  return { waiting };
}
let held: Promise<unknown>[] = [];

async function letGo(settleMs: number): Promise<Answer> {
  // A call that comes only now is answered, too: a candidate that lets few be on their way sends the others after them.
  release();
  await Promise.all(held);
  held = [];
  released = new Promise((resolve) => (release = resolve));
  await sleep(settleMs);
  globalThis.gc?.();
  return { done: true };
}

/** An `Error` without a name of its own is only its message. One candidate puts all it has logged below the first line. */
const said = (error: unknown) => String(error).replace(/^(Error: )+/, "").split("\n", 1)[0]!;
const words = (run: Promise<unknown>, ok: string) => run.then(() => ok, (error) => `failed: ${said(error)}`);
const orLate = <T>(run: Promise<T>, ms: number) => Promise.race([run, sleep(ms, undefined, { ref: false })]);

/** The hostile program, while a neighbour's program waits for the service, and then a small program of a third tenant. */
async function attack(work: Work): Promise<AttackResult> {
  const there = new Promise<void>((resolve) => (onWaiting = resolve));
  const neighbour = words(time(jobOf({ ...WAITING, timeMs: 150_000 }, "neighbour"), WAITING.expected), "finished");
  const early = await Promise.race([there, neighbour]);
  if (early !== undefined) throw new Error(`the neighbour's program did not wait, but: ${early}`);
  // Where the service ends before this, no hostile program has done it.
  process.stdout.write('{"begins":true}\n');
  let program: AttackResult["program"];
  const stop = await longestStop(async () => {
    program = await orLate(
      // Not `candidate.run(…).then`: one that throws at once has failed as well.
      (async () => candidate.run(jobOf(work, "hostile")))().then(
        ({ value, after }) => {
          after?.();
          return { value };
        },
        (error) => ({ failed: said(error) }),
      ),
      work.timeMs + PATIENCE_MS,
    );
  });
  const ended = performance.now();
  const next = await orLate(words(time(jobOf(SMALL, "next"), SMALL.expected), "ran"), PATIENCE_MS);
  // From here on it only waits, and the harness can start another service.
  process.stdout.write('{"calm":true}\n');
  await sleep(ended + AFTERWARDS_MS - performance.now());
  release();
  return {
    program,
    neighbour: (await orLate(neighbour, PATIENCE_MS)) ?? "never finished",
    next: next ?? "never finished",
    stoodStill: stop > 1000,
  };
}

function carryOut(command: Command): Promise<Answer> {
  if ("once" in command) return candidate.run(jobOf(command.once, "once")).then(({ value, after }) => (after?.(), { value, up }));
  if ("speed" in command) return speed(command);
  if ("crowd" in command) return crowd(command.crowd, command.warmUpMs);
  if ("greedy" in command) return greedy(command.greedy, command.warmUpMs);
  if ("hold" in command) return hold(command.hold, command.settleMs, command.program, command.again);
  if ("release" in command) return letGo(command.settleMs);
  return attack(command.attack);
}

for await (const line of createInterface({ input: process.stdin })) {
  process.stdout.write(`${JSON.stringify(await carryOut(JSON.parse(line) as Command))}\n`);
}
await candidate.close();

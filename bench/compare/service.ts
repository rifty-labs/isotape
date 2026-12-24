/**
 * The service: a Node process that runs other people's programs with one candidate. It reads commands from stdin, one
 * JSON a line, and answers each with one line. All times are taken here, where the caller of a program is.
 *
 * `node service.ts CANDIDATE`
 */
import { deepStrictEqual } from "node:assert/strict";
import { performance } from "node:perf_hooks";
import { createInterface } from "node:readline";
import { setTimeout as sleep } from "node:timers/promises";
import type { Candidate, HostFunction, Job } from "./candidate.ts";
import { type Bytes, type CROWDS, type GREEDY, SMALL, WAITING, type Work } from "./work.ts";

/** What the harness asks for. */
export type Command =
  /** Runs it so many times without a clock, then with one. */
  | { readonly speed: Work; readonly newTenant: boolean; readonly pauseMs: number; readonly warmUp: number; readonly samples: number }
  | { readonly crowd: (typeof CROWDS)[number] }
  | { readonly greedy: typeof GREEDY }
  /** Starts so many programs, each of another tenant, that wait. Answers when all of them do. */
  | { readonly hold: number }
  /** Lets them end. */
  | { readonly release: true }
  | { readonly attack: Work };

/** Of a series of programs, in milliseconds. */
export interface Times {
  readonly each: readonly number[];
  /** How long the event loop was at work, for each program. */
  readonly busy: readonly number[];
  /** The longest time it did nothing else, in a series of its own. */
  readonly stop: number;
}
export interface CrowdTimes {
  readonly each: readonly number[];
  readonly elapsed: number;
  readonly busy: number;
  readonly stop: number;
}
export interface GreedyTimes {
  readonly alone: readonly number[];
  readonly beside: readonly number[];
}
export interface AttackResult {
  /** The candidate's words, or `undefined`: it had not ended after `PATIENCE_MS`. */
  readonly program: { readonly value: unknown } | { readonly failed: string } | undefined;
  readonly neighbour: string;
  readonly next: string;
  /** The event loop stood still for more than a second. */
  readonly stoodStill: boolean;
}
export type Answer = Times | CrowdTimes | GreedyTimes | AttackResult | { readonly cannot: string } | { readonly done: true };

/** So long after its limit a program is said not to end. */
const PATIENCE_MS = 10_000;
/**
 * So much longer the neighbour's program runs. A process that is damaged may end later than the program that did it:
 * isotape's does after 15 seconds at the latest, with everything that still runs in it.
 */
const AFTERWARDS_MS = 17_000;

const { open } = (await import(`./candidates/${process.argv[2]}.ts`)) as { open(): Candidate | Promise<Candidate> };
const candidate = await open();

const isBytes = (input: unknown): input is Bytes => typeof input === "object" && input !== null && "bytes" in input;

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

const jobOf = (work: Work, tenant: string, prepared?: unknown): Job => ({
  tenant,
  program: work.program,
  input: isBytes(work.input) ? new Uint8Array(work.input.bytes).fill(7) : work.input,
  host: Object.fromEntries(work.host.map((name) => [name, HOST[name]!])),
  prepared,
  timeMs: work.timeMs,
});

/** Milliseconds up to the result. It is checked, and what the run left is put away, once the clock has stopped. */
async function time(job: Job, expected: unknown, started = performance.now()): Promise<number> {
  const { value, after } = await candidate.run(job);
  const elapsed = performance.now() - started;
  after?.();
  deepStrictEqual(value, expected);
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

async function speed(command: Extract<Command, { speed: Work }>): Promise<Answer> {
  const { speed: work, newTenant, pauseMs, warmUp, samples } = command;
  if (work.prepared !== undefined && candidate.prepare === undefined) return { cannot: "has no prepared environment" };
  const prepared = work.prepared === undefined ? undefined : await candidate.prepare!(work.prepared);
  const job = jobOf(work, "tenant", prepared);
  const next = () => time(newTenant ? { ...job, tenant: `tenant-${++tenants}` } : job, work.expected);
  for (let i = 0; i < warmUp; i++) {
    await next();
    await sleep(pauseMs);
  }

  const each: number[] = [];
  const busy: number[] = [];
  for (let i = 0; i < samples; i++) {
    const before = performance.eventLoopUtilization();
    each.push(await next());
    // What a candidate does right after the result belongs to it, too.
    await sleep(pauseMs);
    busy.push(performance.eventLoopUtilization(before).active);
  }
  const stop = await longestStop(async () => {
    for (let i = 0; i < Math.min(samples, 10); i++) {
      await next();
      await (pauseMs > 1 ? sleep(pauseMs) : nextEvent());
    }
  });
  return { each, busy, stop };
}

/** `atOnce` callers, each of which starts the next program as soon as it has a result. */
async function crowd({ tenants, atOnce, rounds }: (typeof CROWDS)[number]): Promise<CrowdTimes> {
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
  await round(tenants);
  const before = performance.eventLoopUtilization();
  const started = performance.now();
  const each = await round(tenants * rounds);
  const elapsed = performance.now() - started;
  const busy = performance.eventLoopUtilization(before).active / each.length;
  const stop = await longestStop(() => round(tenants * 2));
  return { each, elapsed, busy, stop };
}

/** What the candidates say when the time limit has ended a program. */
const TIME_IS_UP = /^limit '(wall|cpu)'$|^Script execution timed out\.$|^InternalError: interrupted$/;

async function greedy({ programs, work, neighbour }: typeof GREEDY): Promise<GreedyTimes> {
  const job = jobOf(SMALL, "neighbour");
  const run = () => timeAmongOthers(job, SMALL.expected);
  for (let i = 0; i < 20; i++) await run();
  const alone: number[] = [];
  for (let i = 0; i < neighbour; i++) alone.push(await run());

  let left = programs;
  // One that ends in another way would not be in anybody's way so long. It ends the service, loudly.
  const loop = async () => {
    const how = await candidate.run(jobOf(work, "greedy")).then(() => "it came to its end", said);
    if (!TIME_IS_UP.test(how)) throw new Error(`an endless loop did not end by its time limit, but: ${how}`);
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
    void start();
    do beside.push(await run());
    while (left > 0);
  });
  // The neighbour always has a program that waits, so one of them waited through the longest stop.
  const slowest = Math.max(...beside);
  if (stop > work.timeMs / 2 && slowest < stop / 2) {
    throw new Error(`the event loop stood still for ${stop} ms, and the neighbour's slowest program took ${slowest} ms`);
  }
  return { alone, beside };
}

/** isotape's spare process starts up to two seconds later. After this it stands in every reading of the memory. */
const SETTLE_MS = 3_000;

let tenantsHeld = 0;

/** Each time with tenants that have not been there. */
async function hold(count: number): Promise<Answer> {
  // The first tenant, so that what a candidate has only once is not counted as one tenant's.
  for (let i = 0; i < 3; i++) await time(jobOf(SMALL, "tenant"), SMALL.expected);
  const all = new Promise<void>((resolve) => {
    waiting = 0;
    onWaiting = () => waiting === count && resolve();
  });
  const mine = Array.from({ length: count }, () => time(jobOf(WAITING, `held-${tenantsHeld++}`), WAITING.expected));
  held.push(...mine);
  await Promise.race([all, Promise.all(mine)]);
  await sleep(SETTLE_MS);
  globalThis.gc?.();
  return { done: true };
}
let held: Promise<unknown>[] = [];

async function letGo(): Promise<Answer> {
  release();
  released = new Promise((resolve) => (release = resolve));
  await Promise.all(held);
  held = [];
  await sleep(SETTLE_MS);
  globalThis.gc?.();
  return { done: true };
}

/** An `Error` without a name of its own is only its message. */
const said = (error: unknown) => String(error).replace(/^(Error: )+/, "");
const words = (run: Promise<unknown>, ok: string) => run.then(() => ok, (error) => `failed: ${said(error)}`);
const orLate = <T>(run: Promise<T>, ms: number) => Promise.race([run, sleep(ms, undefined, { ref: false })]);

/** The hostile program, while a neighbour's program waits for the service, and then a small program of a third tenant. */
async function attack(work: Work): Promise<AttackResult> {
  const there = new Promise<void>((resolve) => (onWaiting = resolve));
  const neighbour = words(time(jobOf({ ...WAITING, timeMs: 60_000 }, "neighbour"), WAITING.expected), "finished");
  const early = await Promise.race([there, neighbour]);
  if (early !== undefined) throw new Error(`the neighbour's program did not wait, but: ${early}`);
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
  if ("speed" in command) return speed(command);
  if ("crowd" in command) return crowd(command.crowd);
  if ("greedy" in command) return greedy(command.greedy);
  if ("hold" in command) return hold(command.hold);
  if ("release" in command) return letGo();
  return attack(command.attack);
}

for await (const line of createInterface({ input: process.stdin })) {
  process.stdout.write(`${JSON.stringify(await carryOut(JSON.parse(line) as Command))}\n`);
}
await candidate.close();

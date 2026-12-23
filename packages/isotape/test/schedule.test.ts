/** The rules of who runs next and which process makes room, with made-up runs and processes. */
import assert from "node:assert/strict";
import { test } from "node:test";
import { heapOf, nextStep, type Place, type Rules, type Step, Turns, type Work } from "../src/schedule.ts";
import { cases, Random } from "./protocol/random.ts";

/** In ms, as if it were real. */
const LONGEST = 30_000;
/** A process that is to end and still has runs is ended after this long. */
const LATE = 10_000;
/** One that is not ready is ended after this long. */
const START = 20_000;
/** What takes a moment takes less than this: the end of a process, or of a run that was cancelled. */
const MOMENT = 100;
const HEAP = 3584;

interface Run extends Work {
  startedAt: number;
  stoppedAt: number;
  endsAt: number;
  handed: number;
}

class Process implements Place {
  readonly domain: string;
  runs: Run[] = [];
  taken = 0;
  idleSince: number;
  isReady = false;
  readyAt: number;
  leavingSince = Infinity;
  goneAt = Infinity;
  /** The same, but nobody is told before. */
  exitsAt = Infinity;
  successor: Process | undefined;

  constructor(domain: string, now: number, readyAt: number) {
    this.domain = domain;
    this.idleSince = now;
    this.readyAt = readyAt;
  }

  get heapMiB(): number {
    return this.runs.reduce((sum, run) => sum + heapOf(run), 0);
  }

  get idle(): boolean {
    return this.runs.length === 0;
  }

  get isLeaving(): boolean {
    return this.leavingSince < Infinity;
  }

  get isEnding(): boolean {
    return this.goneAt < Infinity;
  }

  /** When it is idle at the latest, if its runs have begun. */
  get guess(): number {
    const ends = this.runs.map(({ startedAt, stoppedAt, request }) => Math.min(stoppedAt, startedAt + request.limits.wallMs));
    return Math.min(this.leavingSince + LATE, Math.max(0, ...ends));
  }

  /** The same. Nobody can know before it is ready: until then it does not even give back a cancelled run. */
  get idleBy(): number {
    return this.isReady || this.isLeaving ? this.guess : Infinity;
  }

  /** Whether runs wait in it for their begin. */
  get isStarting(): boolean {
    return !this.isReady && !this.isLeaving && this.runs.some(({ stoppedAt }) => stoppedAt === Infinity);
  }
}

/** What the test knows of a tenant with a run that waits, from what has happened and not from the line. */
interface Waits {
  /** When its first run began to wait, or its last one started: a number that grows with each such event. */
  since: number;
  /** Who has started a run since then that this one could have started instead, and how often. */
  readonly passed: Map<string, number>;
  /** Who has got a process since then, while this one needed one. */
  readonly housed: Map<string, number>;
}

/** Some tenants, whose runs come and end at random times, and what `nextStep` makes of it. */
class Round {
  readonly random: Random;
  readonly rules: Rules;
  readonly often: number;
  readonly turns = new Turns<Run, Process>();
  now = 0;
  events = 0;
  came = 0;
  started = 0;
  /** In the order they came. */
  waiting: Run[] = [];
  processes: Process[] = [];
  readonly waits = new Map<string, Waits>();
  /** The one that waits for longest, and since when it is that one. */
  first: { name: string; since: number; at: number } | undefined;
  /** The first of those that need a process, and by when it was to have one at the latest. */
  promised = { since: -1, by: Infinity };

  constructor(seed: number) {
    const random = (this.random = new Random(seed));
    this.rules = {
      maxRuns: 1 + random.below(5),
      maxRunsPerTenant: 1 + random.below(3),
      maxProcesses: 1 + random.below(5),
      shared: random.below(6) === 0,
    };
    this.often = random.pick([600, 3000, 12_000]);
  }

  /** Those with a run that waits, the longest first, with that run. */
  tenants(): Asks[] {
    const { shared, maxRunsPerTenant, maxProcesses } = this.rules;
    const places = this.processes.filter(({ successor }) => successor === undefined);
    const all: Asks[] = [];
    for (const [name, waits] of this.waits) {
      const run = this.waiting.find(({ request }) => request.tenant === name)!;
      const domain = shared ? "" : name;
      const process = this.processes.find((one) => one.domain === domain && !one.isLeaving);
      const isAtMost = this.running(name) >= maxRunsPerTenant;
      const waitsForOwn = places.some((one) => one.domain === domain && one.isLeaving && !one.idle && !one.isEnding);
      const isFull = places.length >= maxProcesses;
      const fits = process === undefined || process.heapMiB + heapOf(run) <= HEAP;
      const needsProcess = process === undefined && isFull && !isAtMost && !waitsForOwn;
      all.push({ name, waits, run, process, isAtMost, needsProcess, isStuck: process === undefined && isFull && waitsForOwn, fits, isBehind: false });
    }
    all.sort((a, b) => a.waits.since - b.waits.since);
    // In a shared process heap is short for all, and the first one that waits for it goes first.
    if (shared) for (const asks of all.slice(all.findIndex(({ isAtMost }) => !isAtMost) + 1)) asks.isBehind = true;
    return all;
  }

  running(name: string): number {
    return this.processes.flatMap(({ runs }) => runs).filter(({ request }) => request.tenant === name).length;
  }

  /** Since when a tenant waits that needs this process, or the place of it when it is gone. It needs only one. */
  since(process: Process): number {
    const { domain } = process;
    if (this.rules.shared) return Infinity;
    const own = this.processes.filter((one) => one.domain === domain && one.successor === undefined);
    // Of those that are leaving the first to be gone.
    const goneBy = (one: Process) => (one.isEnding ? one.idleSince - 1e9 : one.idleBy);
    const needed = own.find(({ isLeaving }) => !isLeaving) ?? own.sort((a, b) => goneBy(a) - goneBy(b))[0];
    return needed === process ? (this.waits.get(domain)?.since ?? Infinity) : Infinity;
  }

  /** Those that could be made idle or ended for this one: whose tenant does not wait for longer. */
  candidates({ waits }: Asks): Process[] {
    return this.processes.filter((one) => one.successor === undefined && this.since(one) >= waits.since);
  }

  /** All steps there are now, each checked. */
  settle(): void {
    for (;;) {
      const tenants = this.tenants();
      const places = this.rules.maxRuns - this.processes.reduce((sum, { runs }) => sum + runs.length, 0);
      this.checkWait(tenants[0]);
      const step = nextStep(this.rules, this.turns, new Set(this.processes));
      if (places <= 0) return assert.equal(step, undefined, "more than `maxRuns` run");
      const claimed = this.claimed(tenants);
      const own = tenants.find(({ name }) => name === step?.tenant.name)?.process;
      const isBeside = own !== undefined && claimed.has(own);
      for (const asks of tenants) {
        if (step === undefined) assert.equal(this.reason(asks, claimed), "", `a run of ${asks.name} waits`);
        if (step?.tenant.name === asks.name) break;
        assert.ok(!this.couldStart(asks, claimed), "one that waits for longer could start");
        if (isBeside) assert.equal(this.reason(asks, claimed), "", "one that waits for longer could go beside its first");
      }
      if (step === undefined) return this.checkPromise(tenants.find(({ needsProcess }) => needsProcess));
      this.checkStep(step, tenants, claimed);
      this.start(step, tenants);
    }
  }

  /** Processes that are to be idle for those that need one, the first of them first. */
  claimed(tenants: Asks[]): Map<Process, Asks> {
    const claimed = new Map<Process, Asks>();
    for (const asks of tenants) {
      if (!asks.needsProcess) continue;
      const [first] = this.candidates(asks)
        .filter((process) => !claimed.has(process))
        .sort((a, b) => (a.idleBy === b.idleBy ? a.guess - b.guess : a.idleBy - b.idleBy));
      if (first !== undefined) claimed.set(first, asks);
    }
    return claimed;
  }

  couldStart(asks: Asks, claimed: Map<Process, Asks>): boolean {
    if (asks.isAtMost || asks.isStuck || asks.isBehind) return false;
    if (asks.needsProcess) return this.candidates(asks).some(({ idle, isEnding }) => idle || isEnding);
    return asks.fits && (asks.process === undefined || !claimed.has(asks.process));
  }

  /** With places left, each that waits must have a reason. What is wrong if it has none. */
  reason(asks: Asks, claimed: Map<Process, Asks>): string {
    if (this.couldStart(asks, claimed)) return "for nothing";
    const { process, fits, isAtMost } = asks;
    const isBeside = !this.rules.shared && process !== undefined && process.isStarting && process.taken < this.rules.maxRunsPerTenant;
    return fits && !isAtMost && isBeside ? "though its process has not begun" : "";
  }

  /** However many come after it, the first waits for its own runs, a place, a process that starts, and one that ends. */
  checkWait(first: Asks | undefined): void {
    if (first?.waits.since !== this.first?.since) {
      this.first = first && { name: first.name, since: first.waits.since, at: this.now };
    }
    if (this.first === undefined) return;
    assert.ok(this.now - this.first.at <= 4 * LONGEST + LATE + START, "the first in line waits too long");
  }

  /** If no process is idle, the first gets the one that was to be idle first, or another one before that. */
  checkPromise(first: Asks | undefined): void {
    if (first === undefined) return;
    const { since } = first.waits;
    if (since !== this.promised.since) this.promised = { since, by: Infinity };
    assert.ok(this.now <= this.promised.by + MOMENT, "a process was to be idle by now, and the first has none");
    for (const { idleBy } of this.candidates(first)) {
      // Not in the past, if a run was cancelled before its process was ready.
      this.promised.by = Math.min(this.promised.by, Math.max(this.now, idleBy));
    }
  }

  checkStep({ tenant, instead }: Step<Run, Process>, tenants: Asks[], claimed: Map<Process, Asks>): void {
    const asks = tenants.find(({ name }) => name === tenant.name);
    assert.ok(asks !== undefined && tenant.next === asks.run, "a later run of a tenant goes first");
    assert.ok(!asks.isAtMost, "a tenant is over its maximum");
    assert.ok(asks.fits, "its process has no heap left for it");
    const { process } = asks;
    if (process !== undefined) {
      assert.equal(instead, undefined, "a process was ended for a run that has one");
      if (!claimed.has(process)) return;
      assert.ok(process.isStarting, "a run took the process that was to be idle for one that waits for longer");
      assert.ok(process.taken < this.rules.maxRunsPerTenant, "a process that is not ready takes more and more");
      return;
    }
    if (instead === undefined) return assert.ok(!asks.needsProcess && !asks.isStuck, "more than `maxProcesses`");
    assert.ok(asks.needsProcess, "a process was ended, and there may be more or its tenant has one at work");
    const free = this.candidates(asks).filter(({ idle, isEnding }) => idle || isEnding);
    assert.ok(free.includes(instead), "a process was ended that is not idle, or whose tenant waits for longer");
    if (instead.isEnding) return;
    for (const other of free) {
      assert.ok(!other.isEnding, "a process was ended, and another one ends anyway");
      const [own, its] = [this.since(instead), this.since(other)];
      assert.ok(own > its || (own === its && instead.idleSince <= other.idleSince), "not the one to end first");
    }
  }

  /**
   * The bound, for each that waits: every other one gets ahead of it at most once. What counts is a run it could have
   * started instead, had there been one more place, and a process while it needed one.
   */
  checkPassed(name: string, isNew: boolean, tenants: Asks[]): void {
    const { shared } = this.rules;
    const count = (counts: Map<string, number>, what: string) => {
      const times = (counts.get(name) ?? 0) + 1;
      counts.set(name, times);
      assert.ok(times <= 1, `a tenant got ahead of another one ${times} times, by ${what}`);
    };
    for (const [at, asks] of tenants.entries()) {
      const { waits, process, isAtMost, needsProcess, isStuck, fits } = asks;
      if (asks.name === name || isAtMost || isStuck) continue;
      if (needsProcess && isNew) count(waits.housed, "a process");
      const isFree = this.candidates(asks).some(({ idle, isEnding }) => idle || isEnding);
      // One that has waited for longer may be promised its process, and then it needs another one.
      const mayLose = process !== undefined && tenants.slice(0, at).some((other) => other.needsProcess);
      // In a shared process, heap is what the others have.
      if (shared || (needsProcess ? isFree : fits && !mayLose)) count(waits.passed, "a run");
    }
  }

  start(step: Step<Run, Process>, tenants: Asks[]): void {
    const run = step.tenant.next!;
    const { tenant: name, limits } = run.request;
    let process = this.turns.open.get(this.rules.shared ? "" : name);
    const isNew = process === undefined;
    if (process === undefined) {
      const { random } = this;
      const readyAt = this.now + (random.below(12) === 0 ? Infinity : random.below(random.pick([MOMENT, START])));
      process = new Process(this.rules.shared ? "" : name, this.now, readyAt);
      this.processes.push(process);
      this.turns.open.set(process.domain, process);
      // One that waits for longer has got a place that came free, perhaps the one that was promised.
      if ((this.waits.get(name)?.since ?? Infinity) < this.promised.since) this.promised.by = Infinity;
      if (step.instead !== undefined) {
        this.end(step.instead);
        step.instead.successor = process;
      }
    }
    this.waiting.splice(this.waiting.indexOf(run), 1);
    if (this.random.below(12) === 0) {
      // It cannot be sent. It took nothing from anybody, so nothing changes for its tenant.
      this.turns.withdraw(run);
      this.gone(name);
      if (isNew) this.end(process);
      return;
    }
    this.checkPassed(name, isNew, tenants);
    this.turns.started(run);
    this.waits.delete(name);
    this.begins(name);
    process.runs.push(run);
    process.taken++;
    run.startedAt = this.now;
    // Many go on up to their limit: only then does it matter which process was to be idle first.
    run.endsAt = process.isReady ? this.now + this.lasts(limits.wallMs) : Infinity;
    this.started++;
  }

  lasts(wallMs: number): number {
    return this.random.pick([wallMs, 1 + this.random.below(wallMs)]);
  }

  /** If this tenant has a run that waits, it begins to wait anew. */
  begins(name: string): void {
    if (this.waits.has(name) || !this.waiting.some(({ request }) => request.tenant === name)) return;
    this.waits.set(name, { since: this.events++, passed: new Map(), housed: new Map() });
  }

  /** A run of this tenant waits no more. */
  gone(name: string): void {
    if (!this.waiting.some(({ request }) => request.tenant === name)) this.waits.delete(name);
  }

  leave(process: Process): void {
    process.leavingSince = Math.min(process.leavingSince, this.now);
    if (this.turns.open.get(process.domain) === process) this.turns.open.delete(process.domain);
  }

  /** It is gone a moment later. */
  end(process: Process): void {
    this.leave(process);
    process.goneAt = Math.min(process.goneAt, this.now + this.random.below(MOMENT));
  }

  come(): void {
    const { random } = this;
    // No two take the same time, so that it is clear which process is idle first.
    const wallMs = random.pick([150, 3000, LONGEST - 1]) + this.came / 1e6;
    const request = { tenant: `t${random.below(6)}`, limits: { heapMiB: random.pick([300, 1300, 2000, HEAP - 48]), wallMs } };
    const run = { order: this.came++, request, startedAt: 0, stoppedAt: Infinity, endsAt: Infinity, handed: 0 };
    this.queue(run);
  }

  queue(run: Run): void {
    this.waiting.push(run);
    this.waiting.sort((a, b) => a.order - b.order);
    this.turns.wait(run);
    this.begins(run.request.tenant);
  }

  /** The next thing that happens by itself, until then. False if there is none. */
  happen(until: number): boolean {
    let next = { at: Infinity, happens: () => {} };
    const at = (at: number, happens: () => void) => {
      if (at < next.at) next = { at, happens };
    };
    for (const process of this.processes) {
      if (process.isEnding) at(process.goneAt, () => this.lose(process));
      else if (process.exitsAt < Infinity) at(process.exitsAt, () => this.lose(process));
      else {
        at(process.leavingSince + LATE, () => this.end(process));
        if (!process.isReady) {
          at(process.readyAt, () => this.ready(process));
          at(process.idleSince + START, () => this.end(process));
        }
      }
      for (const run of process.runs) at(run.endsAt, () => this.leavePlace(run, process));
    }
    if (next.at === Infinity || next.at > until) return false;
    this.now = Math.max(this.now, next.at);
    next.happens();
    return true;
  }

  ready(process: Process): void {
    process.isReady = true;
    process.readyAt = Infinity;
    for (const run of process.runs) {
      run.startedAt = this.now;
      run.endsAt = this.now + (run.stoppedAt === Infinity ? this.lasts(run.request.limits.wallMs) : this.random.below(MOMENT));
    }
  }

  /** It is gone with all it has. */
  lose(process: Process): void {
    this.leave(process);
    for (const run of process.runs) this.turns.left(run);
    this.processes.splice(this.processes.indexOf(process), 1);
  }

  leavePlace(run: Run, process: Process): void {
    process.runs.splice(process.runs.indexOf(run), 1);
    this.turns.left(run);
    if (!process.idle) return;
    if (process.isReady) process.idleSince = this.now;
    if (process.isLeaving) this.end(process);
  }

  /** What does not happen by itself. */
  disturb(): void {
    const { random } = this;
    if (random.below(10) === 0 && this.waiting.length > 0) {
      const [run] = this.waiting.splice(random.below(this.waiting.length), 1);
      this.turns.withdraw(run!);
      this.gone(run!.request.tenant);
    }
    if (random.below(6) > 0 || this.processes.length === 0) return;
    const process = random.pick(this.processes);
    const run = process.idle ? undefined : random.pick(process.runs);
    switch (random.below(5)) {
      case 0:
        if (process.successor === undefined) this.lose(process);
        break;
      case 1:
        // It takes no more runs, and may give back one that it has not begun.
        if (run === undefined || (!process.isReady && random.below(2) === 0)) return this.end(process);
        this.leave(process);
        if (!process.isReady) {
          // It has exited by itself, and its runs are lost a moment later.
          process.exitsAt = Math.min(process.exitsAt, this.now + random.below(MOMENT));
          return;
        }
        if (run.stoppedAt === Infinity && run.handed++ < 2) {
          this.leavePlace(run, process);
          run.endsAt = Infinity;
          this.queue(run);
        }
        break;
      default:
        // The caller cancels one, or as many as there are.
        for (const one of random.below(2) === 0 ? process.runs : process.runs.slice(0, 1)) {
          if (one.stoppedAt < Infinity) continue;
          one.stoppedAt = this.now;
          // One that has been sent to a process that is not ready stays until that is, or is ended.
          if (process.isReady || random.below(2) === 0) one.endsAt = Math.min(one.endsAt, this.now + random.below(MOMENT));
        }
    }
  }

  play(runs: number): void {
    while (this.came < runs) {
      const next = this.now + this.random.below(this.often);
      while (this.happen(next)) this.settle();
      this.now = next;
      // Sometimes many of them at once.
      for (let more = this.random.pick([0, 0, 0, 4]); more >= 0; more--) this.come();
      this.settle();
      this.disturb();
      this.settle();
    }
    while (this.happen(Infinity)) this.settle();
    assert.equal(this.waiting.length, 0, "runs are left that never start");
    assert.deepEqual([this.turns.line.size, this.turns.tenants.size, this.turns.running], [0, 0, 0], "a tenant is kept");
  }
}

/** A tenant with a run that waits, and what is in its way. */
interface Asks {
  readonly name: string;
  readonly waits: Waits;
  readonly run: Run;
  /** The one that takes its runs. */
  readonly process: Process | undefined;
  readonly isAtMost: boolean;
  /** Whether that needs the place of another one. */
  readonly needsProcess: boolean;
  /** Whether that waits for the end of its last one. */
  readonly isStuck: boolean;
  /** Whether its process has heap for it. */
  readonly fits: boolean;
  /** Whether another one that waits for longer needs the same process. */
  isBehind: boolean;
}

test("whatever comes and ends: each tenant gets ahead of another one that waits at most once", () => {
  const { ISOTAPE_SEED } = process.env;
  const { count } = cases(100_000);
  let started = 0;
  for (let seed = Number(ISOTAPE_SEED ?? 1); started < count; seed++) {
    const round = new Round(seed);
    try {
      round.play(100);
    } catch (error) {
      const where = JSON.stringify({ ...round.rules, now: round.now, started: round.started });
      throw new Error(`To see it again: ISOTAPE_SEED=${seed}. ${where}`, { cause: error });
    }
    started += round.started;
  }
});

/** What `nextStep` looks at, for tenants with some runs each. */
function looks(rules: Rules, tenants: number, runsEach: number, prepare: (turns: Turns<Run, Process>, make: Make) => Process[]) {
  const turns = new Turns<Run, Process>();
  let came = 0;
  const make: Make = (tenant, heapMiB = 128) => {
    const request = { tenant, limits: { heapMiB, wallMs: 1000 } };
    return { order: came++, request, startedAt: 0, stoppedAt: Infinity, endsAt: Infinity, handed: 0 };
  };
  const processes = prepare(turns, make);
  for (let i = 0; i < runsEach; i++) for (let j = 0; j < tenants; j++) turns.wait(make(`t${j}`));
  const seen = { tenants: 0, processes: 0 };
  const note = <T>(all: { readonly size: number } & Iterable<T>, what: keyof typeof seen) => ({
    size: all.size,
    *[Symbol.iterator](): Generator<T> {
      for (const one of all) {
        seen[what]++;
        yield one;
      }
    },
  });
  const { open, running } = turns;
  const waiting = { line: note(turns.line, "tenants"), tenants: turns.tenants, open, running };
  return { step: nextStep(rules, waiting, note(new Set(processes), "processes")), ...seen };
}

type Make = (tenant: string, heapMiB?: number) => Run;

test("a step costs the same however many runs and tenants wait, and next to nothing if none does", () => {
  const rules = { maxRuns: 32, maxRunsPerTenant: 4, maxProcesses: 8, shared: false };
  /** Each of so many tenants has a process, with so many runs at work. The first ones, or others than those that wait. */
  const busy = (count: number, each: number, heapMiB?: number, name = "t") => (turns: Turns<Run, Process>, make: Make) =>
    Array.from({ length: count }, (_, i) => {
      const process = new Process(`${name}${i}`, 0, 0);
      process.isReady = true;
      turns.open.set(process.domain, process);
      for (let j = 0; j < each; j++) {
        const run = make(process.domain, heapMiB);
        turns.wait(run);
        turns.started(run);
        process.runs.push(run);
      }
      return process;
    });
  const inOne = (count: number) => (turns: Turns<Run, Process>, make: Make) => {
    const [process] = busy(1, count, 1100)(turns, make);
    turns.open.set("", process!);
    return [process!];
  };
  // The usual one: its process is idle, and nobody else waits.
  const { step, ...seen } = looks(rules, 1, 1, busy(8, 0));
  assert.equal(step?.tenant.name, "t0");
  assert.deepEqual(seen, { tenants: 1, processes: 0 });
  // A new tenant, and there may be more processes.
  const { step: first, ...few } = looks(rules, 1, 1, busy(7, 0, undefined, "idle"));
  assert.equal(first?.tenant.name, "t0");
  assert.deepEqual(few, { tenants: 1, processes: 0 });
  const most: [string, Rules, Parameters<typeof looks>[3], number, number][] = [
    ["no place is free", rules, busy(8, 4), 0, 0],
    ["all processes are busy", rules, busy(8, 1, undefined, "busy"), 8 + 1, 8],
    ["tenants are at their maximum", { ...rules, maxRuns: 1000 }, busy(8, 4), 8 + 1, 8],
    ["no heap is left", { ...rules, shared: true }, inOne(3), 1, 0],
    ["no heap is left, and some are at their maximum", { ...rules, shared: true, maxRunsPerTenant: 3 }, inOne(3), 2, 0],
  ];
  for (const [what, rules, prepare, tenants, processes] of most) {
    for (const [count, each] of [[20, 1], [20, 500], [10_000, 1]] as const) {
      const seen = looks(rules, count, each, prepare);
      assert.equal(seen.step, undefined, what);
      assert.ok(seen.tenants <= tenants, `${what}, ${count} tenants with ${each}: looks at ${seen.tenants} tenants`);
      assert.ok(seen.processes <= processes, `${what}, ${count} tenants with ${each}: looks at ${seen.processes} processes`);
    }
  }
});

/** The rules of who runs next and which process makes room, with made-up runs and processes. */
import assert from "node:assert/strict";
import { test } from "node:test";
import { nextStep, type State } from "../src/schedule.ts";
import { cases, Random } from "./protocol/random.ts";

const LONGEST = 1000;
/** A process that is to end and still has runs is ended after this long. */
const LATE = 300;

interface Run {
  readonly order: number;
  readonly tenant: number;
  readonly heap: number;
  readonly wall: number;
  startedAt: number;
  endsAt: number;
}

class Process {
  readonly tenant: number;
  runs: Run[] = [];
  idleSince: number;
  leavingSince = Infinity;
  goneAt = Infinity;

  constructor(tenant: number, now: number) {
    this.tenant = tenant;
    this.idleSince = now;
  }

  get idle(): boolean {
    return this.runs.length === 0;
  }

  get isEnding(): boolean {
    return this.goneAt < Infinity;
  }

  get busyUntil(): number {
    return Math.min(this.leavingSince + LATE, Math.max(0, ...this.runs.map((run) => run.startedAt + run.wall)));
  }
}

interface Next extends Run {
  readonly process: Process | undefined;
  readonly fits: boolean;
}

/** Some tenants, whose runs come and end at random times, and what `nextStep` makes of it. */
class Round {
  readonly random: Random;
  readonly maxRuns: number;
  readonly maxRunsPerTenant: number;
  readonly maxProcesses: number;
  readonly often: number;
  now = 0;
  came = 0;
  started = 0;
  waiting: Run[] = [];
  processes: Process[] = [];
  /** The first in line, since when, and by when it was to have a process at the latest. */
  first: { order: number; since: number; by: number } | undefined;

  constructor(seed: number) {
    this.random = new Random(seed);
    this.maxRuns = 1 + this.random.below(5);
    this.maxRunsPerTenant = 1 + this.random.below(3);
    this.maxProcesses = 1 + this.random.below(5);
    this.often = this.random.pick([20, 100, 400]);
  }

  /** The next run of each tenant that is not at its maximum, in their order. */
  next(): Next[] {
    const all = new Map<number, Next>();
    for (const run of this.waiting) {
      const running = this.processes.flatMap(({ runs }) => runs).filter(({ tenant }) => tenant === run.tenant);
      if (all.has(run.tenant) || running.length >= this.maxRunsPerTenant) continue;
      const process = this.processes.find((one) => one.tenant === run.tenant && one.leavingSince === Infinity);
      const used = process?.runs.reduce((sum, { heap }) => sum + heap, 0) ?? 0;
      all.set(run.tenant, { ...run, process, fits: used + run.heap <= 100 });
    }
    return [...all.values()];
  }

  /** All steps there are now, each checked. */
  settle(): void {
    for (;;) {
      const waiting = this.next();
      const places = this.maxRuns - this.processes.reduce((sum, { runs }) => sum + runs.length, 0);
      const state: State<Next, Process> = {
        waiting,
        processes: this.processes,
        places,
        full: this.processes.length >= this.maxProcesses,
        waitingFor: (process) => waiting.find((run) => run.process === process),
      };
      this.checkWait(waiting[0]);
      const step = nextStep(state);
      if (step === undefined) {
        this.checkPromise(waiting[0], state);
        return checkRest(waiting, state);
      }
      if ("start" in step) {
        checkStart(step.start, waiting, state);
        this.start(step.start);
      } else {
        checkEnd(step.end, waiting, state);
        this.end(step.end);
      }
    }
  }

  /** However many come after it: the first run waits for a place, for a process, and for a place again at most. */
  checkWait(first: Next | undefined): void {
    if (first?.order !== this.first?.order) this.first = first && { order: first.order, since: this.now, by: Infinity };
    if (this.first === undefined) return;
    assert.ok(this.now - this.first.since <= 3 * LONGEST + LATE, "the first run waits too long");
  }

  /** If no process is idle, the first run gets the one that was to be idle first, or another one before that. */
  checkPromise(first: Next | undefined, state: State<Next, Process>): void {
    if (first === undefined || first.process !== undefined || state.places === 0 || endingOf(state) > 0) return;
    assert.ok(this.now < this.first!.by, "a process was to be idle by now, and the first run has none");
    const others = this.processes.filter((process) => ownOf(state, process) > first.order);
    this.first!.by = Math.min(this.first!.by, ...others.map(({ busyUntil }) => busyUntil));
  }

  start({ order, tenant, process }: Next): void {
    if (process === undefined) this.processes.push((process = new Process(tenant, this.now)));
    const run = this.waiting.splice(this.waiting.findIndex((one) => one.order === order), 1)[0]!;
    run.startedAt = this.now;
    // Many go on up to their limit: only then does it matter which process was to be idle first.
    run.endsAt = this.now + this.random.pick([run.wall, 1 + this.random.below(run.wall)]);
    process.runs.push(run);
    this.started++;
  }

  /** It is gone a moment later. */
  end(process: Process): void {
    process.leavingSince = Math.min(process.leavingSince, this.now);
    process.goneAt = Math.min(process.goneAt, this.now + 1 + this.random.below(3));
  }

  come(): void {
    const { random } = this;
    const run = { tenant: random.below(6), heap: random.pick([10, 40, 60, 100]), wall: random.pick([5, 100, LONGEST]) };
    this.waiting.push({ ...run, order: this.came++, startedAt: 0, endsAt: 0 });
  }

  /** The next thing that happens by itself. False if there is none until then. */
  happen(until: number): boolean {
    let at = Infinity;
    for (const { runs, isEnding, goneAt, leavingSince } of this.processes) {
      at = Math.min(at, isEnding ? goneAt : leavingSince + LATE, ...runs.map(({ endsAt }) => endsAt));
    }
    if (at === Infinity || at > until) return false;
    this.now = at;
    this.processes = this.processes.filter(({ goneAt }) => goneAt > this.now);
    for (const process of this.processes) {
      const { length } = process.runs;
      process.runs = process.runs.filter(({ endsAt }) => endsAt > this.now);
      if (length > 0 && process.idle) process.idleSince = this.now;
      const isLate = process.leavingSince + LATE <= this.now;
      if (isLate || (process.idle && process.leavingSince < Infinity)) this.end(process);
    }
    return true;
  }

  play(runs: number): void {
    while (this.came < runs) {
      const next = this.now + this.random.below(this.often);
      while (this.happen(next)) this.settle();
      this.now = next;
      this.come();
      this.settle();
      if (this.random.below(20) > 0 || this.processes.length === 0) continue;
      // One takes no more runs, or is gone with all it has.
      const process = this.random.pick(this.processes);
      if (this.random.below(3) === 0) this.processes.splice(this.processes.indexOf(process), 1);
      else if (process.idle) this.end(process);
      else process.leavingSince = Math.min(process.leavingSince, this.now);
      this.settle();
    }
    while (this.happen(Infinity)) this.settle();
    assert.equal(this.waiting.length, 0, "runs are left that never start");
  }
}

const homeless = (waiting: Next[]) => waiting.filter(({ process }) => process === undefined);
const endingOf = (state: State<Next, Process>) => [...state.processes].filter(({ isEnding }) => isEnding).length;
/** The order of the run a process stays for. */
const ownOf = (state: State<Next, Process>, process: Process) => state.waitingFor(process)?.order ?? Infinity;

function checkStart(run: Next, waiting: Next[], state: State<Next, Process>): void {
  assert.ok(state.places > 0, "more than `maxRuns` run");
  assert.ok(run.process !== undefined || !state.full, "there are more than `maxProcesses`");
  assert.ok(run.fits, "its process has no heap left for it");
  const earlier = waiting.filter(({ order }) => order < run.order);
  const needy = homeless(earlier);
  assert.ok(needy.length === 0 || state.full, "a free process went to a later run");

  // Those that a process is about to end for start in a moment, and need their places then.
  const served = Math.min(needy.length, endingOf(state));
  assert.ok(state.places > served, "a later run took a place that an earlier one needs in a moment");
  // For each of the others there has to be a process that gets no new runs, and this one did not.
  const left = [...state.processes].filter((process) => !process.isEnding && process !== run.process);
  const owns = left.map((process) => ownOf(state, process)).sort((a, b) => b - a);
  // The latest has the fewest to choose from: only those that stay for no run before it.
  for (const [i, { order }] of needy.slice(served).reverse().entries()) {
    assert.ok(i < owns.length && owns[i]! > order, "a later run took the process that an earlier one needs");
  }
  checkHeldBack(earlier, needy.length - served);
}

/** A run that could start waits only if its process is to make room for an earlier one: one process for each. */
function checkHeldBack(waiting: Next[], promises: number): void {
  const could = waiting.filter(({ process, fits }) => process !== undefined && fits);
  assert.ok(could.length <= promises, "a run waits that could start");
}

function checkEnd(process: Process, waiting: Next[], state: State<Next, Process>): void {
  assert.ok(process.idle && !process.isEnding, "a process was ended that is not idle");
  assert.ok(state.full, "a process was ended, and there may be more");
  const ending = endingOf(state);
  const run = homeless(waiting)[ending];
  assert.ok(run !== undefined, "a process was ended, and no run needs one");
  assert.ok(ownOf(state, process) > run.order, "a process was ended that an earlier run waits for");
  const before = waiting.filter(({ order, process, fits }) => order < run.order && process !== undefined && fits);
  assert.ok(state.places > ending + before.length, "a process was ended for a run that could not start yet");
  for (const other of state.processes) {
    if (!other.idle || other.isEnding || other === process) continue;
    const [own, its] = [ownOf(state, process), ownOf(state, other)];
    assert.ok(own > its || (own === its && process.idleSince <= other.idleSince), "not the one to end first");
  }
}

/** Nothing more is done now, so no run may wait for something that is free. */
function checkRest(waiting: Next[], state: State<Next, Process>): void {
  const needy = homeless(waiting);
  const ending = endingOf(state);
  if (state.places <= Math.min(needy.length, ending)) return;
  assert.ok(needy.length === 0 || state.full, "a run waits, and there may be more processes");
  const run = needy[ending];
  for (const process of state.processes) {
    const isFree = process.idle && !process.isEnding && run !== undefined && ownOf(state, process) > run.order;
    assert.ok(!isFree, "a run waits beside an idle process");
  }
  for (const [i, { order }] of waiting.entries()) {
    const before = homeless(waiting.slice(0, i)).length;
    if (state.places > Math.min(before, ending)) {
      checkHeldBack(waiting.filter((one) => one.order <= order), Math.max(0, before - ending));
    }
  }
}

test("whatever comes and ends: a later run gets only what the earlier ones leave", () => {
  const { ISOTAPE_SEED } = process.env;
  const { count } = cases(20_000);
  let started = 0;
  for (let seed = Number(ISOTAPE_SEED ?? 1); started < count; seed++) {
    const round = new Round(seed);
    try {
      round.play(100);
    } catch (error) {
      const { maxRuns, maxRunsPerTenant, maxProcesses, now } = round;
      const where = JSON.stringify({ maxRuns, maxRunsPerTenant, maxProcesses, now, started: round.started });
      throw new Error(`To see it again: ISOTAPE_SEED=${seed}. ${where}`, { cause: error });
    }
    started += round.started;
  }
});

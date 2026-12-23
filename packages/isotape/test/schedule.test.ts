/** The rules of who runs next and which process makes room, with made-up runs and processes. */
import assert from "node:assert/strict";
import { test } from "node:test";
import { nextStep, type State, type Step } from "../src/schedule.ts";
import { cases, Random } from "./protocol/random.ts";

const LONGEST = 1000;
/** A process that is to end and still has runs is ended after this long. */
const LATE = 300;
/** What takes a moment takes less than this: the end of a process, or of a run that was cancelled. */
const MOMENT = 4;

interface Run {
  readonly order: number;
  readonly tenant: number;
  readonly heap: number;
  readonly wall: number;
  startedAt: number;
  /** Its wall limit, or when it was cancelled. */
  until: number;
  endsAt: number;
  handed: number;
}

class Process {
  readonly domain: string;
  runs: Run[] = [];
  idleSince: number;
  leavingSince = Infinity;
  goneAt = Infinity;
  isReplaced = false;

  constructor(domain: string, now: number) {
    this.domain = domain;
    this.idleSince = now;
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

  get busyUntil(): number {
    return Math.min(this.leavingSince + LATE, Math.max(0, ...this.runs.map(({ until }) => until)));
  }
}

interface Next extends Run {
  readonly name: string;
  readonly process: Process | undefined;
  readonly fits: boolean;
}

/** Some tenants, whose runs come and end at random times, and what `nextStep` makes of it. */
class Round {
  readonly random: Random;
  readonly maxRuns: number;
  readonly maxRunsPerTenant: number;
  readonly maxProcesses: number;
  readonly shared: boolean;
  readonly often: number;
  now = 0;
  came = 0;
  started = 0;
  waiting: Run[] = [];
  processes: Process[] = [];
  /** The first in line, and since when. */
  first: { order: number; since: number } | undefined;
  /** The first of those that may start now, and by when it was to have a process at the latest. */
  promised = { order: -1, by: Infinity };

  constructor(seed: number) {
    this.random = new Random(seed);
    this.maxRuns = 1 + this.random.below(5);
    this.maxRunsPerTenant = 1 + this.random.below(3);
    this.maxProcesses = 1 + this.random.below(5);
    this.shared = this.random.below(8) === 0;
    this.often = this.random.pick([20, 100, 400]);
  }

  /** The next run for each process there is or has to be, in their order. */
  next(): Next[] {
    const all = new Map<string, Next>();
    const running = this.processes.flatMap(({ runs }) => runs);
    for (const run of this.waiting) {
      const name = this.nameOf(run);
      const own = running.filter(({ tenant }) => tenant === run.tenant).length;
      if (all.has(name) || own >= this.maxRunsPerTenant) continue;
      const process = this.processes.find((one) => one.domain === name && !one.isLeaving);
      const used = process?.runs.reduce((sum, { heap }) => sum + heap, 0) ?? 0;
      all.set(name, { ...run, name, process, fits: used + run.heap <= 100 });
    }
    return [...all.values()];
  }

  nameOf({ tenant }: Run): string {
    return this.shared ? "" : String(tenant);
  }

  /** All steps there are now, each checked. */
  settle(): void {
    for (;;) {
      const waiting = this.next();
      const processes = this.processes.filter(({ isReplaced }) => !isReplaced);
      const state: State<Next, Process> = {
        waiting,
        processes,
        places: this.maxRuns - this.processes.reduce((sum, { runs }) => sum + runs.length, 0),
        full: processes.length >= this.maxProcesses,
        waitingFor: (process) =>
          process.isLeaving ? undefined : this.waiting.find((run) => this.nameOf(run) === process.domain),
      };
      this.checkWait(this.waiting[0]);
      const step = nextStep(state);
      if (step === undefined) {
        if (state.places > 0) checkPassed(waiting, state);
        return this.checkPromise(waiting[0], state);
      }
      checkStart(step, waiting, state);
      this.start(step);
    }
  }

  /**
   * However many come after it: the first run waits for one of its tenant, for a place, for a process, and for a
   * place again at most.
   */
  checkWait(first: Run | undefined): void {
    if (first?.order !== this.first?.order) this.first = first && { order: first.order, since: this.now };
    if (this.first === undefined) return;
    assert.ok(this.now - this.first.since <= 4 * LONGEST + LATE, "the first run waits too long");
  }

  /** If no process is idle, the first run gets the one that was to be idle first, or another one before that. */
  checkPromise(first: Next | undefined, state: State<Next, Process>): void {
    if (first === undefined || first.process !== undefined || state.places <= 0) return;
    if (waitsForOwn(first, state)) return;
    if (first.order !== this.promised.order) this.promised = { order: first.order, by: Infinity };
    assert.ok(this.now <= this.promised.by + MOMENT, "a process was to be idle by now, and the first run has none");
    for (const process of state.processes) {
      if (ownOf(state, process) > first.order) this.promised.by = Math.min(this.promised.by, process.busyUntil);
    }
  }

  start({ run: { order, name, process }, instead }: Step<Next, Process>): void {
    // An earlier one whose tenant was at its maximum may take the process that was to be idle.
    if (order < this.promised.order) this.promised = { order: -1, by: Infinity };
    if (process === undefined) {
      this.processes.push((process = new Process(name, this.now)));
      if (instead !== undefined) {
        this.end(instead);
        instead.isReplaced = true;
      }
    }
    const run = this.waiting.splice(this.waiting.findIndex((one) => one.order === order), 1)[0]!;
    run.startedAt = this.now;
    // No two are the same, so that it is clear which process is idle first.
    run.until = this.now + run.wall + order / 1e6;
    // Many go on up to their limit: only then does it matter which process was to be idle first.
    run.endsAt = this.random.pick([run.until, this.now + 1 + this.random.below(run.wall)]);
    process.runs.push(run);
    this.started++;
  }

  /** It is gone a moment later. */
  end(process: Process): void {
    process.leavingSince = Math.min(process.leavingSince, this.now);
    process.goneAt = Math.min(process.goneAt, this.now + this.random.below(MOMENT));
  }

  come(): void {
    const { random } = this;
    const run = { tenant: random.below(6), heap: random.pick([10, 40, 60, 100]), wall: random.pick([5, 100, LONGEST]) };
    this.waiting.push({ ...run, order: this.came++, startedAt: 0, until: 0, endsAt: 0, handed: 0 });
  }

  /** The next thing that happens by itself, until then. False if there is none. */
  happen(until: number): boolean {
    let next = { at: Infinity, happens: () => {} };
    const at = (at: number, happens: () => void) => {
      if (at < next.at) next = { at, happens };
    };
    for (const process of this.processes) {
      if (process.isEnding) at(process.goneAt, () => this.processes.splice(this.processes.indexOf(process), 1));
      else at(process.leavingSince + LATE, () => this.end(process));
      for (const run of process.runs) at(run.endsAt, () => this.leavePlace(run, process));
    }
    if (next.at === Infinity || next.at > until) return false;
    this.now = Math.max(this.now, next.at);
    next.happens();
    return true;
  }

  leavePlace(run: Run, process: Process): void {
    process.runs.splice(process.runs.indexOf(run), 1);
    if (!process.idle) return;
    process.idleSince = this.now;
    if (process.leavingSince < Infinity) this.end(process);
  }

  /** What does not happen by itself. */
  disturb(): void {
    const { random } = this;
    if (random.below(10) === 0 && this.waiting.length > 0) {
      this.waiting.splice(random.below(this.waiting.length), 1);
    }
    if (random.below(10) > 0 || this.processes.length === 0) return;
    const process = random.pick(this.processes);
    const run = process.idle ? undefined : random.pick(process.runs);
    switch (random.below(4)) {
      case 0:
        // It is gone with all it has.
        if (!process.isReplaced) this.processes.splice(this.processes.indexOf(process), 1);
        break;
      case 1:
        // It takes no more runs, and may give back one that it has not begun.
        if (run === undefined) return this.end(process);
        process.leavingSince = Math.min(process.leavingSince, this.now);
        if (run.handed++ < 2) {
          this.leavePlace(run, process);
          this.waiting.push(run);
          this.waiting.sort((a, b) => a.order - b.order);
        }
        break;
      default:
        // The caller cancels it.
        if (run === undefined || run.until < this.now) return;
        run.until = this.now + run.order / 1e6;
        run.endsAt = Math.min(run.endsAt, this.now + random.below(MOMENT));
    }
  }

  play(runs: number): void {
    while (this.came < runs) {
      const next = this.now + this.random.below(this.often);
      while (this.happen(next)) this.settle();
      this.now = next;
      this.come();
      this.settle();
      this.disturb();
      this.settle();
    }
    while (this.happen(Infinity)) this.settle();
    assert.equal(this.waiting.length, 0, "runs are left that never start");
  }
}

/** The order of the run a process stays for, whether that may start now or not. */
const ownOf = (state: State<Next, Process>, process: Process) => state.waitingFor(process)?.order ?? Infinity;

function checkStart({ run, instead }: Step<Next, Process>, waiting: Next[], state: State<Next, Process>): void {
  assert.ok(state.places > 0, "more than `maxRuns` run");
  assert.ok(run.fits, "its process has no heap left for it");
  const promised = checkPassed(waiting.filter(({ order }) => order < run.order), state);
  if (run.process !== undefined) {
    assert.equal(instead, undefined, "a process was ended for a run that has one");
    assert.ok(!promised.has(run.process), "a later run took the process that was to be idle for an earlier one");
    return;
  }
  if (instead === undefined) return assert.ok(!state.full, "there are more than `maxProcesses`");
  assert.ok(state.full, "a process was ended, and there may be more");
  assert.ok(!waitsForOwn(run, state), "a tenant took a second place while its first process is still at work");
  const free = freeFor(run, state);
  assert.ok(free.includes(instead), "a process was ended that is not idle, or that an earlier run waits for");
  if (instead.isEnding) return;
  for (const other of free) {
    const [own, its] = [ownOf(state, instead), ownOf(state, other)];
    assert.ok(!other.isEnding, "a process was ended, and another one ends anyway");
    assert.ok(own > its || (own === its && instead.idleSince <= other.idleSince), "not the one to end first");
  }
}

/** Its tenant still has runs in a process that takes no more: it gets no place of another one. */
function waitsForOwn({ name }: Next, state: State<Next, Process>): boolean {
  return [...state.processes].some((one) => one.domain === name && one.isLeaving && !one.idle && !one.isEnding);
}

/** The processes whose place it could have now. */
function freeFor({ order }: Next, state: State<Next, Process>): Process[] {
  return [...state.processes].filter((one) => (one.idle || one.isEnding) && ownOf(state, one) > order);
}

/**
 * These wait while a later one starts, or while there are places left. Each has to have a reason: its process has no
 * heap left for it or is to be idle for an earlier run, or it needs one and there is none, or it waits for its
 * tenant's last one. The processes that are to be idle for them.
 */
function checkPassed(passed: Next[], state: State<Next, Process>): Set<Process> {
  const promised = new Set<Process>();
  for (const run of passed) {
    if (run.process !== undefined) {
      assert.ok(!run.fits || promised.has(run.process), "a run waits that could start");
      continue;
    }
    assert.ok(state.full, "a run waits, and there may be more processes");
    if (waitsForOwn(run, state)) continue;
    assert.equal(freeFor(run, state).length, 0, "a run waits beside an idle process");
    let first: Process | undefined;
    for (const process of state.processes) {
      if (promised.has(process) || ownOf(state, process) < run.order) continue;
      if (first === undefined || process.busyUntil < first.busyUntil) first = process;
    }
    if (first !== undefined) promised.add(first);
  }
  return promised;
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
      const { maxRuns, maxRunsPerTenant, maxProcesses, shared, now } = round;
      const where = JSON.stringify({ maxRuns, maxRunsPerTenant, maxProcesses, shared, now, started: round.started });
      throw new Error(`To see it again: ISOTAPE_SEED=${seed}. ${where}`, { cause: error });
    }
    started += round.started;
  }
});

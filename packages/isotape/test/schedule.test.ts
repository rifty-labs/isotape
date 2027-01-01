/** The rules of who runs next and in which process, with made-up runs and processes. */
import assert from "node:assert/strict";
import { test } from "node:test";
import { type Kept, MOST_WITHOUT_ROOM, nextStep, type Place, type Rules, type Step, type Tenant, Turns, type Work } from "../src/schedule.ts";
import { LATEST_MS } from "../src/separated.ts";
import { numberOf } from "../src/tenant-number.ts";
import { cases, Random } from "./protocol/random.ts";

/** In ms, as if it were real. */
const LONGEST = 30_000;
/** A process that is to end and still has runs is ended after this long. */
const LATE = 10_000;
/** So many processes may hand a run back, however hard others try. */
const HANDED_BACK = 2;
/** One that is not ready is ended after this long. */
const START = 20_000;
/** A program that does not stop is back after this long, or lost. */
const LOST = 4000;
/** What the thread of a program that has ended does, mostly nothing. */
const STAYS = [...Array<undefined>(8).fill(undefined), "does not stop", "makes forms"] as const;
/** What takes a moment takes less than this: the end of a process, or of a run that was cancelled. */
const MOMENT = 100;
const HEAP = 3584;

/** What a run counts with in its process, in MiB: docs/protocol.md, "Heap". */
function shareOf({ request: { limits, environment } }: Work): number {
  return limits.heapMiB + 48 + (environment?.wastedMiB ?? 0);
}

interface Run extends Work {
  startedAt: number;
  stoppedAt: number;
  endsAt: number;
  handed: number;
  neverUp: number;
  foundNoRoom: boolean;
  noRoomIn?: number;
}

/** How often somebody asked for the heap that is taken in a process. */
let heapLooks = 0;

/** How many there were. */
let processes = 0;

class Process implements Place {
  readonly domain: string;
  runs: Run[] = [];
  /** Programs that have ended and whose threads go on: whose, when that is decided, and whether they only make forms. */
  staying: { readonly tenant: string; until: number; readonly makesForms: boolean }[] = [];
  taken = 0;
  /** Those that were there when a run last found no room. */
  beside: readonly Run[] = [];
  idleSince: number;
  isReady = false;
  readyAt: number;
  leavingSince = Infinity;
  isWornOut = false;
  /** Whose programs have left the most in it, if it is worn out and was for all. */
  wornBy: string | undefined;
  /** All that ever had a run in it. */
  readonly had = new Set<string>();
  /** Whether it was started for one run alone. */
  readonly isForOne: boolean;
  readonly number = ++processes;
  goneAt = Infinity;
  /** Whether it was the spare one and never was up. */
  isBeside = false;
  isJustGiven = false;
  /** Whether it had runs when it took no more. */
  wasBusy: boolean;
  /** The same, but nobody is told before. */
  exitsAt = Infinity;
  successor: Process | undefined;

  constructor(domain: string, now: number, readyAt: number, isForOne = false) {
    this.domain = domain;
    this.isForOne = this.wasBusy = isForOne;
    this.idleSince = now;
    this.readyAt = readyAt;
  }

  get heapMiB(): number {
    heapLooks++;
    return this.runs.reduce((sum, run) => sum + shareOf(run), 0);
  }

  get idle(): boolean {
    return this.runs.length === 0;
  }

  get isFull(): boolean {
    return this.runs.some((run) => this.beside.includes(run));
  }

  get makesForms(): boolean {
    return this.staying.some(({ makesForms }) => makesForms);
  }

  get isLeaving(): boolean {
    return this.isForOne || this.isWornOut || this.leavingSince < Infinity;
  }

  get isEnding(): boolean {
    return this.goneAt < Infinity;
  }

  /** When it is idle at the latest, if its runs have begun. */
  get guess(): number {
    return Math.max(0, ...this.runs.map(({ startedAt, stoppedAt, request }) => Math.min(stoppedAt, startedAt + request.limits.wallMs)));
  }

  /** The same. Nobody can know before it is ready: until then it does not even give back a cancelled run. */
  get idleBy(): number {
    return this.isReady ? this.guess : Infinity;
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
  /** Whether a tenant makes each process take no more as soon as it can, and all it has not begun comes back. */
  readonly isUnderAttack: boolean;
  readonly turns = new Turns<Run, Process>();
  now = 0;
  events = 0;
  came = 0;
  started = 0;
  /** How many runs got a process of their own because of what their tenant has left in one that is still there. */
  kept = 0;
  /** How many got one because they had found no room, and none that takes others could be had. */
  sentOn = 0;
  /** Whether there are more than `maxProcesses`. */
  hasMore = false;
  /** How many runs had started each time that a process was to be kept for one that had room in none. */
  readonly keptAt: number[] = [];
  /** How often there came to be several processes of all. */
  further = 0;
  /** How many runs of each tenant's neighbours have started when it last came to wait with none of its own at work. */
  readonly startsBefore = new Map<string, number>();
  /** How many had started when the last one did for which a process was kept, or when that was cancelled. */
  startsKept = 0;
  /** Whose turn it is to have a process kept. It stays so if that process is gone. */
  turnOf: string | undefined;
  /** By when a kept process has room at the latest, if it is still the same one. */
  keptBy: { readonly process: Process; readonly run: Run; readonly by: number } | undefined;
  /** Of each tenant that has worn out a process, those that were open when it did that and no other was worn out by it. */
  readonly couldWear = new Map<string, Process[]>();
  /** Tenants whose runs were together in a process that held too much. */
  readonly separated = new Set<string>();
  /** How many runs came back for the first time, and how many again. */
  readonly handedBack = [0, 0, 0];
  /** In the order they came. */
  waiting: Run[] = [];
  processes: Process[] = [];
  readonly waits = new Map<string, Waits>();
  /** The one that waits for longest, and since when it is that one. */
  first: { name: string; since: number; at: number } | undefined;
  /** The first of those that need a process, and by when it was to have one at the latest. */
  promised = { since: -1, by: Infinity };
  constructor(seed: number, rules?: Rules) {
    const random = (this.random = new Random(seed));
    this.rules = rules ?? {
      maxRuns: 1 + random.below(5),
      maxRunsPerTenant: 1 + random.below(3),
      maxProcesses: 1 + random.below(5),
      shared: random.below(3) === 0,
      // Here come few tenants. So it is less than it is for users, or no round would see what those behind it get.
      mostWithoutRoom: random.pick([1, 2, 100]),
    };
    this.often = random.pick([600, 3000, 12_000]);
    this.isUnderAttack = random.below(4) === 0;
  }

  /**
   * The places that are taken: a process that waits for another one to be gone has that one's. `ending`: of those that
   * `maxProcesses` counts.
   */
  places() {
    const all = this.processes.filter(({ successor, isBeside }) => successor === undefined && !isBeside);
    const taking = all.filter(({ isLeaving }) => !isLeaving).length;
    return { all: all.length, taking, ending: all.filter(({ isEnding, isForOne }) => isEnding && !isForOne).length };
  }

  /** Those with a run that waits, the longest first, with that run. */
  tenants(): Asks[] {
    const { shared, maxRunsPerTenant, maxProcesses } = this.rules;
    const { all: places, taking, ending } = this.places();
    const all: Asks[] = [];
    for (const [name, waits] of this.waits) {
      const run = this.waiting.find(({ request }) => request.tenant === name)!;
      let isAlone = run.handed - run.neverUp >= HANDED_BACK || this.isMarked(name) || (!shared && run.foundNoRoom);
      // It keeps no room from anybody there.
      if (shared && run.foundNoRoom && this.hasItsPart(name, run)) isAlone = true;
      let process = isAlone ? undefined : shared ? this.oldestWithRoom(run, false) : this.processes.find((one) => one.domain === name && !one.isLeaving);
      const isAtMost = this.running(name) >= maxRunsPerTenant || (shared && !isAlone && this.hasItsPart(name, run));
      const mayOpen = places < this.most && taking + ending < maxProcesses;
      const mayFollow = taking < maxProcesses && this.processes.some((one) => one.successor === undefined && one.isEnding && (!one.isForOne || places >= this.most));
      if (shared && !isAlone && process === undefined && !mayOpen && !mayFollow) {
        // Only the worker knows whether a full one has room for it after all. Sent away once, it asks no more and does not wait.
        if (run.foundNoRoom) isAlone = true;
        else process = this.oldestWithRoom(run, true);
      }
      const isFull = isAlone ? places >= this.most : !mayOpen;
      const fits = process === undefined || process.heapMiB + shareOf(run) <= HEAP;
      const needsProcess = process === undefined && isFull && !isAtMost;
      all.push({ name, waits, run, isAlone, process, isAtMost, needsProcess, fits, isBehind: false });
    }
    all.sort((a, b) => a.waits.since - b.waits.since);
    if (shared) {
      // Runs that have room go past so many that have none. Only those ahead of the one that a process is kept for go past more.
      const without = all.filter((asks) => !asks.isAlone && asks.needsProcess);
      const last = without[(this.rules.mostWithoutRoom ?? MOST_WITHOUT_ROOM) - 1];
      const kept = this.turns.kept?.tenant.name;
      const until = Math.max(last === undefined ? Infinity : all.indexOf(last), all.findIndex(({ name }) => name === kept));
      for (const [at, asks] of all.entries()) {
        const { name, run } = asks;
        if (at <= until) continue;
        // One that was sent away waits behind nobody. So far back nobody looks for another process that it could go to.
        if (!run.foundNoRoom && run.handed - run.neverUp < HANDED_BACK) asks.isBehind = true;
        else all[at] = { ...asks, isAlone: true, process: undefined, isAtMost: this.running(name) >= maxRunsPerTenant, fits: true, needsProcess: places >= this.most };
      }
    }
    return all;
  }

  /** The first process of all with room, but for one that is kept for the run of another tenant. */
  oldestWithRoom(run: Run, isFull: boolean): Process | undefined {
    const { kept } = this.turns;
    return this.processes.find((one) => {
      const isKept = kept?.process === one && kept.tenant.name !== run.request.tenant;
      return !one.isLeaving && (one.isFull || one.number === run.noRoomIn) === isFull && !isKept && one.heapMiB + shareOf(run) <= HEAP;
    });
  }

  /** Whether the runs of a tenant hold so much that another one is not its due: only where not each can have a process. */
  hasItsPart(name: string, run: Run): boolean {
    const { maxRuns, maxProcesses } = this.rules;
    // What is in a process that takes no more keeps no room from anybody.
    const open = this.processes.filter(({ isLeaving }) => !isLeaving);
    const own = open.flatMap(({ runs }) => runs).filter(({ request }) => request.tenant === name);
    const heap = own.reduce((sum, one) => sum + shareOf(one), shareOf(run));
    return maxProcesses < maxRuns && own.length > 0 && heap > (maxProcesses * HEAP) / 2;
  }

  /** Whether it waits, has none at work, and since then as many have started as may be at work at once. */
  isDue({ name }: Asks): boolean {
    const since = Math.max(this.startsBefore.get(name) ?? Infinity, this.startsKept);
    return this.running(name) === 0 && this.started - since >= this.rules.maxRuns;
  }

  /** Whether a process of all is worn out by it and still there, or it was in one where all had to go, a while ago. */
  isMarked(name: string): boolean {
    return this.rules.shared && (this.separated.has(name) || this.processes.some(({ wornBy }) => wornBy === name));
  }

  /** The process holds too much: it takes no more, and all it has go. Those of all are separated for a while. */
  goTogether(process: Process): void {
    this.leave(process);
    for (const run of process.runs) {
      run.stoppedAt = Math.min(run.stoppedAt, this.now);
      run.endsAt = Math.min(run.endsAt, this.now + this.random.below(MOMENT));
      if (!this.rules.shared || process.isForOne) continue;
      const { tenant } = run.request;
      this.separated.add(tenant);
      this.turns.separated.add([numberOf(tenant)]);
    }
  }

  /** The time of that is over for one of them. */
  joinAgain(): void {
    const [tenant] = this.separated;
    if (tenant === undefined) return;
    this.separated.delete(tenant);
    this.turns.separated.add([numberOf(tenant)], performance.now() - LATEST_MS);
  }

  /** The bound for all processes, also those that take no more runs. */
  get most(): number {
    return Math.max(this.rules.maxProcesses, this.rules.maxRuns + 1);
  }

  /** Its runs that have a place, and its programs that did not stop: as long as they or their processes live. */
  running(name: string): number {
    const runs = this.processes.flatMap(({ runs }) => runs).filter(({ request }) => request.tenant === name);
    return runs.length + this.processes.flatMap(({ staying }) => staying).filter(({ tenant }) => tenant === name).length;
  }

  /**
   * Whom each process is for, or the place of it when it is gone. The one that waits for longest chooses first: its own
   * process, or the first to be idle of all if it needs another one. Nobody needs two.
   */
  owners(tenants: Asks[]): Map<Process, Asks> {
    const owners = new Map<Process, Asks>();
    for (const asks of tenants) {
      const free = this.candidates(asks, owners).sort((a, b) => goneBy(a) - goneBy(b) || a.guess - b.guess);
      // If its own is promised to one ahead, it waits for that one.
      const own = free.find((one) => one === asks.process && !this.rules.shared && !isElsewhere(asks, one));
      const chosen = asks.process !== undefined ? own : asks.needsProcess ? free[0] : undefined;
      if (chosen !== undefined) owners.set(chosen, asks);
    }
    return owners;
  }

  /**
   * Those that could be made idle or ended for this one: nobody who waits for longer has or needs them. Never one that
   * takes no more runs and still has some. One that ends anyway is no help if as many as may take runs, and one that
   * `maxProcesses` does not count only if there are as many as there may ever be.
   */
  candidates({ waits, isAlone }: Asks, owners: Map<Process, Asks>): Process[] {
    const { all, taking } = this.places();
    const mayTake = isAlone || taking < this.rules.maxProcesses;
    return this.processes.filter((one) => {
      if (one.successor !== undefined || (owners.get(one)?.waits.since ?? Infinity) < waits.since) return false;
      if (one.isEnding) return mayTake && (isAlone || !one.isForOne || all >= this.most);
      // None of all is ended for a run that could go there: it has room as soon as it is idle.
      return !one.isLeaving && (isAlone ? one.idle : !this.rules.shared);
    });
  }

  /** The bounds on processes, whatever came before. */
  checkPlaces(): void {
    const { maxProcesses } = this.rules;
    const { all, taking } = this.places();
    assert.ok(taking <= maxProcesses, "more processes take runs than `maxProcesses`");
    assert.ok(all <= this.most, "more processes than there may ever be");
    // It may take a moment longer: of two that end at once, a new one takes the place of either.
    if (all <= maxProcesses) this.hasMore = false;
    else if (!this.hasMore) {
      assert.ok(this.processes.some(({ wasBusy }) => wasBusy), "more than `maxProcesses`, and none was left with runs");
      this.hasMore = true;
    }
  }

  /** All steps there are now, each checked. */
  settle(): void {
    for (;;) {
      this.checkPlaces();
      const tenants = this.tenants();
      const places = this.rules.maxRuns - this.processes.reduce((sum, { runs }) => sum + runs.length, 0);
      this.checkWait(tenants[0]);
      const step = nextStep(this.rules, this.turns, new Set(this.processes));
      if (places <= 0) return assert.equal(step, undefined, "more than `maxRuns` run");
      this.checkKept();
      if (step !== undefined && "keep" in step) {
        this.keep(step.keep, tenants);
        continue;
      }
      const owners = this.owners(tenants);
      const next = tenants.find(({ name }) => name === step?.tenant.name);
      const isBeside = next !== undefined && isPromised(next, owners);
      // An extra run beside the first ones of its process comes last: only if nobody at all could start.
      if (isBeside) for (const asks of tenants) assert.ok(!this.couldStart(asks, owners), "an extra run starts, and another could");
      for (const asks of tenants) {
        if (step === undefined) assert.equal(this.reason(asks, owners), "", `a run of ${asks.name} waits`);
        if (step?.tenant.name === asks.name) break;
        assert.ok(!this.couldStart(asks, owners), "one that waits for longer could start");
        if (isBeside) assert.equal(this.reason(asks, owners), "", "one that waits for longer could go beside its first");
      }
      if (step === undefined && this.rules.shared) {
        const due = tenants.find((asks) => !asks.isAlone && !asks.isAtMost && !asks.isBehind && this.isDue(asks));
        assert.equal(this.turns.kept?.tenant.name, this.turnOf, "a tenant has lost its turn, or had it and has it still");
        const one = tenants.find(({ name }) => name === this.turnOf);
        const hasOne = this.turns.kept?.process?.isLeaving === false;
        assert.ok(one === undefined || one.isAlone || !one.needsProcess || hasOne, "it is the turn of a tenant, and no process is kept");
        return assert.ok(this.turnOf !== undefined || due === undefined, `${due?.name} has waited long enough, and no process is kept`);
      }
      if (step === undefined) return this.checkPromise(tenants.find(({ needsProcess }) => needsProcess), owners);
      this.checkStep(step, tenants, owners);
      this.start(step, tenants, owners);
    }
  }

  /** From now on a process takes no new runs but this one. */
  keep(kept: Kept<Run, Process>, tenants: Asks[]): void {
    const asks = tenants.find(({ name }) => name === kept.tenant.name)!;
    const { run, process, isAlone, isAtMost, needsProcess } = asks;
    assert.ok(this.rules.shared && this.turns.kept?.process === undefined, "a second process is kept");
    assert.ok(this.turnOf === undefined || this.turnOf === asks.name, "it is the turn of another one");
    assert.ok(!isAlone && !isAtMost && needsProcess && process === undefined, "a process is kept for a run that needs none");
    assert.ok(this.turnOf === asks.name || this.isDue(asks), "a process is kept too early");
    assert.ok(kept.process !== undefined && !kept.process.isLeaving, "a process is kept that takes no runs");
    this.turns.kept = kept;
    this.keptAt.push(this.started);
    this.turnOf = asks.name;
    this.keptBy = { process: kept.process, run, by: Math.max(this.now, kept.process.idleBy) };
  }

  /** No other gets into a kept process, so the run has room there when those are over that were in it. */
  checkKept(): void {
    const { kept } = this.turns;
    if (this.keptBy === undefined || kept?.process !== this.keptBy.process || kept.tenant.next !== this.keptBy.run) return;
    const { run, process, by } = this.keptBy;
    assert.ok(this.now <= by + MOMENT || process.heapMiB + shareOf(run) <= HEAP, "a process is kept for a run, and that has no room in time");
  }

  couldStart(asks: Asks, owners: Map<Process, Asks>): boolean {
    if (asks.isAtMost || asks.isBehind) return false;
    if (asks.needsProcess) return this.candidates(asks, owners).some(({ idle, isEnding }) => idle || isEnding);
    return asks.fits && !isPromised(asks, owners);
  }

  /** With places left, each that waits must have a reason. What is wrong if it has none. */
  reason(asks: Asks, owners: Map<Process, Asks>): string {
    if (this.couldStart(asks, owners)) return "for nothing";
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
    // Where runs with room go past it, so many of them may have to end before a process is kept, for it or one before it.
    const passing = this.rules.shared ? 2 * this.rules.maxRuns : 0;
    assert.ok(this.now - this.first.at <= (4 + passing) * LONGEST + START, "the first in line waits too long");
  }

  /** If no process is idle, the first gets the one that was to be idle first, or another one before that. */
  checkPromise(first: Asks | undefined, owners: Map<Process, Asks>): void {
    if (first === undefined) return;
    const { since } = first.waits;
    if (since !== this.promised.since) this.promised = { since, by: Infinity };
    assert.ok(this.now <= this.promised.by + MOMENT, "a process was to be idle by now, and the first has none");
    for (const { idleBy } of this.candidates(first, owners)) {
      // Not in the past, if a run was cancelled before its process was ready.
      this.promised.by = Math.min(this.promised.by, Math.max(this.now, idleBy));
    }
  }

  checkStep({ tenant, process: to, instead, isAlone }: Step<Run, Process>, tenants: Asks[], owners: Map<Process, Asks>): void {
    const asks = tenants.find(({ name }) => name === tenant.name);
    assert.ok(asks !== undefined && tenant.next === asks.run, "a later run of a tenant goes first");
    assert.ok(!asks.isAtMost, "a tenant is over its maximum");
    assert.ok(!asks.isBehind, "a run goes past more that wait than it may");
    assert.ok(asks.fits, "its process has no heap left for it");
    const { process } = asks;
    assert.equal(to, process, "a run goes to another process than its own, or than the oldest with room");
    if (process !== undefined) {
      assert.equal(instead, undefined, "a process was ended for a run that has one");
      if (!isPromised(asks, owners)) return;
      assert.ok(process.isStarting, "a run took the process that was to be idle for one that waits for longer");
      assert.ok(process.taken < this.rules.maxRunsPerTenant, "a process that is not ready takes more and more");
      return;
    }
    assert.equal(isAlone, asks.isAlone, "a run gets a process of its own that needs none, or the reverse");
    if (instead === undefined) return assert.ok(!asks.needsProcess, "more processes than there may be");
    assert.ok(asks.needsProcess, "a process was ended, and there may be more");
    const free = this.candidates(asks, owners).filter(({ idle, isEnding }) => idle || isEnding);
    assert.ok(free.includes(instead), "a process was ended that is not idle, or whose tenant waits for longer");
    if (instead.isEnding) return;
    for (const other of free) {
      assert.ok(!other.isEnding, "a process was ended, and another one ends anyway");
      const [own, its] = [instead, other].map((one) => this.rules.shared ? Infinity : tenants.find((asks) => asks.process === one && !isElsewhere(asks, one))?.waits.since ?? Infinity) as [number, number];
      assert.ok(own > its || (own === its && instead.idleSince <= other.idleSince), "not the one to end first");
    }
  }

  /**
   * The bound, for each that waits: every other one gets ahead of it at most once. What counts is a run it could have
   * started instead, had there been one more place, and a process while it needed one. A process for one run alone is
   * none that it could have had.
   */
  checkPassed({ name }: Tenant<Run>, isNew: boolean, isAlone: boolean, tenants: Asks[], owners: Map<Process, Asks>): void {
    const count = (counts: Map<string, number>, what: string) => {
      const times = (counts.get(name) ?? 0) + 1;
      counts.set(name, times);
      assert.ok(times <= 1, `a tenant got ahead of another one ${times} times, by ${what}`);
    };
    for (const asks of tenants) {
      const { waits, process, isAtMost, needsProcess, isBehind, fits } = asks;
      if (asks.name === name || isAtMost || isBehind) continue;
      if (needsProcess && isNew && (asks.isAlone || !isAlone)) count(waits.housed, "a process");
      const isFree = this.candidates(asks, owners).some(({ idle, isEnding }) => idle || isEnding);
      // One that has waited for longer may be promised its process, and then it needs another one.
      const mayLose = isPromised(asks, owners);
      if (needsProcess ? isFree : fits && !mayLose) count(waits.passed, "a run");
    }
  }

  start(step: Step<Run, Process>, tenants: Asks[], owners: Map<Process, Asks>): void {
    const run = step.tenant.next!;
    const { tenant: name, limits } = run.request;
    const { random } = this;
    this.waiting.splice(this.waiting.indexOf(run), 1);
    if (random.below(12) === 0) {
      // It cannot be sent. It took nothing from anybody, so nothing changes for its tenant or any process.
      this.hadTurn(name);
      this.turns.withdraw(run);
      this.gone(name);
      return;
    }
    let { process } = step;
    this.checkPassed(step.tenant, process === undefined, step.isAlone, tenants, owners);
    if (process === undefined) {
      const readyAt = this.now + (random.below(12) === 0 ? Infinity : random.below(random.pick([MOMENT, START])));
      process = new Process(this.rules.shared ? "" : name, this.now, readyAt, step.isAlone);
      this.processes.push(process);
      if (!step.isAlone) {
        if (this.rules.shared && this.turns.open.has("")) this.further++;
        this.turns.opens(process);
      }
      // One that waits for longer has got a place that came free, perhaps the one that was promised.
      if (this.waits.get(name)!.since < this.promised.since) this.promised.by = Infinity;
      if (step.instead !== undefined) {
        this.end(step.instead);
        step.instead.successor = process;
      }
    }
    this.turns.started(run);
    this.waits.delete(name);
    this.begins(name);
    process.runs.push(run);
    process.had.add(name);
    process.taken++;
    if (step.isAlone && run.handed - run.neverUp < HANDED_BACK) this.isMarked(name) ? this.kept++ : this.sentOn++;
    run.handed++;
    run.startedAt = this.now;
    // Many go on up to their limit: only then does it matter which process was to be idle first.
    run.endsAt = process.isReady ? this.now + this.lasts(limits.wallMs) : Infinity;
    this.started++;
    this.hadTurn(name);
  }

  lasts(wallMs: number): number {
    return this.random.pick([wallMs, 1 + this.random.below(wallMs)]);
  }

  /** If this tenant has a run that waits, it begins to wait anew. */
  begins(name: string): void {
    if (this.waits.has(name) || !this.waiting.some(({ request }) => request.tenant === name)) return;
    this.waits.set(name, { since: this.events++, passed: new Map(), housed: new Map() });
    this.waitsForAll(name);
  }

  /** To call when it begins to wait and when one of its runs is over. */
  waitsForAll(name: string): void {
    if (this.running(name) === 0) this.startsBefore.set(name, this.started);
  }

  /** A run of this tenant waits no more. */
  gone(name: string): void {
    if (!this.waiting.some(({ request }) => request.tenant === name)) this.waits.delete(name);
  }

  /**
   * Its next run has started or waits no more. If a process was kept for it, others start before the next one is, and those
   * that wait already come before it.
   */
  hadTurn(name: string): void {
    if (this.turnOf !== name) return;
    this.turnOf = undefined;
    this.startsKept = this.started;
    this.waits.delete(name);
    this.begins(name);
  }

  /** While it waits. */
  cancel(run: Run): void {
    const { tenant } = run.request;
    const isNext = this.waiting.find(({ request }) => request.tenant === tenant) === run;
    this.waiting.splice(this.waiting.indexOf(run), 1);
    if (isNext) this.hadTurn(tenant);
    this.turns.withdraw(run);
    this.gone(run.request.tenant);
  }

  leave(process: Process): void {
    process.isWornOut = false;
    process.wasBusy ||= !process.idle;
    process.leavingSince = Math.min(process.leavingSince, this.now);
    this.turns.closes(process);
  }

  /** It takes no more, and those it has go on. */
  wearOut(process: Process, by: string): void {
    if (!this.processes.some(({ wornBy }) => wornBy === by)) this.couldWear.set(by, this.processes.filter(({ isLeaving }) => !isLeaving));
    assert.ok(!this.rules.shared || this.couldWear.get(by)!.includes(process), "one has worn out a process of all that began to take runs after the first it wore out");
    process.isWornOut = process.wasBusy = true;
    process.wornBy = by;
    this.turns.closes(process);
    this.mark();
  }

  mark(): void {
    const all = this.rules.shared ? this.processes.flatMap(({ wornBy }) => wornBy ?? []) : [];
    this.turns.marked = new Set(all.map(numberOf));
  }

  /** It is gone a moment later. */
  end(process: Process): void {
    this.leave(process);
    process.goneAt = Math.min(process.goneAt, this.now + this.random.below(MOMENT));
  }

  come(tenant?: string): void {
    const { random } = this;
    // No two take the same time, so that it is clear which process is idle first.
    const wallMs = random.pick([150, 3000, LONGEST - 1]) + this.came / 1e6;
    const heapMiB = random.pick([300, 1300, 2000, HEAP - 48]);
    const environment = heapMiB < 2048 ? random.pick([undefined, { wastedMiB: 0 }, { wastedMiB: 400 }]) : undefined;
    const request = { tenant: tenant ?? `t${random.below(6)}`, limits: { heapMiB, wallMs }, environment };
    const run = { order: this.came++, request, startedAt: 0, stoppedAt: Infinity, endsAt: Infinity, handed: 0, neverUp: 0, foundNoRoom: false };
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
      for (const run of process.runs) at(run.endsAt, () => this.leavePlace(run, process, process.isReady ? this.random.pick(STAYS) : undefined));
      if (!process.isEnding) for (const one of process.staying) at(one.until, () => this.decide(one, process));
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
    for (const { tenant } of process.staying) this.turns.back(tenant);
    this.processes.splice(this.processes.indexOf(process), 1);
    for (const name of [...process.runs.map(({ request }) => request.tenant), ...process.staying.map(({ tenant }) => tenant)]) this.waitsForAll(name);
    this.mark();
  }

  /** Whether the thread of a program that did not stop is back, or lost: then it goes with its process. */
  decide(one: Process["staying"][number], process: Process): void {
    if (this.random.below(one.makesForms ? 10 : 2) !== 1) {
      process.staying.splice(process.staying.indexOf(one), 1);
      this.turns.back(one.tenant);
      return this.waitsForAll(one.tenant);
    }
    one.until = Infinity;
    if (process.idle) this.end(process);
    else this.leave(process);
  }

  leavePlace(run: Run, process: Process, stays?: "does not stop" | "makes forms", isFull = false): void {
    process.runs.splice(process.runs.indexOf(run), 1);
    if (isFull) process.beside = [...process.runs];
    this.turns.left(run, stays !== undefined);
    if (stays !== undefined) {
      const until = this.now + this.random.below(LOST);
      process.staying.push({ tenant: run.request.tenant, until, makesForms: stays === "makes forms" });
    }
    this.waitsForAll(run.request.tenant);
    if (!process.idle) return;
    if (process.isReady) process.idleSince = this.now;
    if (process.isLeaving) this.end(process);
  }

  /** What it has not begun goes back to the queue. That can be all but the one that made it leave. */
  giveBack(process: Process): void {
    // Without another run nothing can have come before it.
    if (process.taken === 1) return;
    for (const run of process.runs.slice(this.random.below(2))) {
      if (run.stoppedAt < Infinity) continue;
      assert.ok(run.handed <= HANDED_BACK, "a run is handed back again and again");
      this.handedBack[run.handed]!++;
      this.leavePlace(run, process);
      run.endsAt = Infinity;
      this.queue(run);
    }
  }

  /** The programs of all but some of its runs have what these need. */
  sendAway(process: Process, runs: Run[]): void {
    for (const run of runs) {
      // Those that were beside it may have ended since.
      if (process.taken === 1 || run.stoppedAt < Infinity || process.isForOne) continue;
      assert.ok(run.handed <= HANDED_BACK, "a run is handed back again and again");
      this.handedBack[run.handed]!++;
      this.leavePlace(run, process, undefined, true);
      run.endsAt = Infinity;
      run.foundNoRoom = true;
      run.noRoomIn = process.number;
      this.queue(run);
    }
  }

  /** What does not happen by itself. */
  disturb(): void {
    const { random } = this;
    if (this.isUnderAttack) {
      for (const process of [...this.processes]) {
        if (process.isEnding || process.leavingSince < Infinity || !process.isReady || process.idle) continue;
        if (random.below(2) === 0) {
          this.sendAway(process, process.runs.slice(1));
          continue;
        }
        this.leave(process);
        this.giveBack(process);
      }
      return;
    }
    if (random.below(10) === 0 && this.waiting.length > 0) {
      this.cancel(random.pick(this.waiting));
    }
    if (random.below(2) > 0 || this.processes.length === 0) return;
    const process = random.pick(this.processes);
    const run = process.idle ? undefined : random.pick(process.runs);
    if (random.below(3) === 0) this.joinAgain();
    switch (random.below(10)) {
      case 9:
        if (process.isReady && !process.isEnding && run !== undefined) this.goTogether(process);
        break;
      case 7:
      case 8:
        if (process.isReady && !process.isEnding && run !== undefined) this.sendAway(process, [run]);
        break;
      case 5:
      case 6:
        // Those it has go on.
        if (run === undefined || !process.isReady || process.isLeaving) break;
        this.wearOut(process, random.pick([...process.had]));
        break;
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
        if (random.below(2) === 0) this.giveBack(process);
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

/** One that is about to be gone comes before all others. */
function goneBy({ isEnding, idle, idleSince, idleBy }: Process): number {
  return isEnding || idle ? idleSince - 1e9 : idleBy;
}

/** Whether the process that takes its runs is for another one that has waited for longer. */
function isPromised({ process, waits }: Asks, owners: Map<Process, Asks>): boolean {
  // A process of all is promised to nobody. If one ahead needs its place, it is idle and that one gets it now.
  return process !== undefined && process.domain !== "" && (owners.get(process)?.waits.since ?? Infinity) < waits.since;
}

/**
 * Whether what this tenant waits for is not in its own process, which is idle: runs in others, or a program that did not
 * stop. The forms that are made there are done soon, and then its next run goes there.
 */
function isElsewhere({ isAtMost }: Asks, own: Process): boolean {
  return own.idle && !own.makesForms && isAtMost;
}

/** A tenant with a run that waits, and what is in its way. */
interface Asks {
  readonly name: string;
  readonly waits: Waits;
  readonly run: Run;
  /** Whether that gets a process that takes no other. */
  readonly isAlone: boolean;
  /** The one that takes its runs. */
  readonly process: Process | undefined;
  readonly isAtMost: boolean;
  /** Whether that needs the place of another one. */
  readonly needsProcess: boolean;
  /** Whether its process has heap for it. */
  readonly fits: boolean;
  /**
   * In processes of all: whether too many ahead of it have no room.
   */
  isBehind: boolean;
}

/** A pool in which each of these processes has runs of these tenants, as many as may go on for ever. None waits yet. */
function scene(rules: Rules, processes: readonly { readonly runs: readonly string[]; readonly is?: "starting" | "leaving" | "worn out" | "for one" }[]) {
  const round = new Round(1, rules);
  const make = (tenant: string, handed = 0, neverUp = 0, heapMiB = 300): Run => {
    const request = { tenant, limits: { heapMiB, wallMs: LONGEST } };
    return { order: round.came++, request, startedAt: 0, stoppedAt: Infinity, endsAt: Infinity, handed, neverUp, foundNoRoom: false };
  };
  const all = processes.map(({ runs, is }) => {
    const process = new Process(rules.shared ? "" : runs[0]!.slice(0, 1), 0, 0, is === "for one");
    process.isReady = true;
    process.wasBusy ||= is !== undefined && is !== "starting";
    process.isWornOut = is === "worn out";
    if (is === "leaving") process.leavingSince = 0;
    for (const tenant of runs) {
      const run = make(tenant);
      round.turns.wait(run);
      round.turns.started(run);
      process.runs.push(run);
      process.had.add(tenant);
      process.taken++;
    }
    round.processes.push(process);
    process.isReady = is !== "starting";
    if (is === undefined || is === "starting") round.turns.opens(process);
    return process;
  });
  /** No run is refused, and each process is ready soon. */
  const settle = () => {
    const { random } = round;
    const below = random.below.bind(random);
    random.below = (n) => (n === 12 ? 1 : below(n));
    round.settle();
    random.below = below;
  };
  /** This one waits. Whether it has a process after all steps there are. */
  const comes = (tenant: string, handed?: number, neverUp?: number, heapMiB?: number) => {
    const run = make(tenant, handed, neverUp, heapMiB);
    round.queue(run);
    settle();
    return round.processes.find(({ runs }) => runs.includes(run));
  };
  /** The oldest run of this tenant that is at work ends. */
  const ends = (tenant: string) => {
    const process = round.processes.find(({ runs }) => runs.some(({ request }) => request.tenant === tenant));
    assert.ok(process !== undefined, `no run of ${tenant} is at work`);
    round.leavePlace(process.runs.find(({ request }) => request.tenant === tenant)!, process);
    settle();
  };
  return { round, all, comes, ends, settle };
}

/** Processes of all, with the other options as they are by default. None is there yet. */
function ofAll(rules: Partial<Rules> = {}) {
  const { comes, ...rest } = scene({ maxRuns: 32, maxRunsPerTenant: 8, maxProcesses: 64, shared: true, ...rules }, []);
  return { ...rest, comes: (tenant: string, heapMiB: number) => comes(tenant, 0, 0, heapMiB) };
}

test("with the default options no run waits for heap, whatever another tenant holds", () => {
  for (const heapMiB of [2048, 900, 448, 128]) {
    const { round, comes } = ofAll();
    for (let i = 0; i < 8; i++) assert.ok(comes("hostile", heapMiB) !== undefined);
    // More of them wait, and hold nobody back.
    for (let i = 0; i < 8; i++) assert.equal(comes("hostile", heapMiB), undefined);
    for (let i = 0; i < 24; i++) assert.ok(comes(`neighbour ${i}`, i % 2 === 0 ? 128 : 2048) !== undefined);
    assert.ok(round.processes.length <= 32);
  }
});

test("a run of all goes to the oldest process with room, and a further one starts only if none has any", () => {
  const { round, comes, ends } = ofAll();
  const first = comes("a", 2048)!;
  const second = comes("b", 2048)!;
  assert.notEqual(second, first);
  assert.equal(comes("c", 1400), first);
  assert.equal(comes("d", 1400), second);
  ends("a");
  assert.equal(comes("e", 2048), first, "though the other one has fewer runs");
  assert.equal(round.processes.length, 2);
});

test("where not every run can have a process, one tenant leaves room for the others", () => {
  for (const [heapMiB, most] of [[128, 8], [176, 8], [256, 5], [448, 3], [900, 1], [2048, 1]] as const) {
    const { round, comes } = ofAll({ maxProcesses: 1 });
    for (let i = 0; i < 9; i++) comes("hostile", heapMiB);
    assert.equal(round.running("hostile"), most, `${heapMiB} MiB`);
    assert.ok(comes("neighbour", 1440) !== undefined, `beside ${most} of ${heapMiB} MiB`);
  }
  // Half of what all processes have, wherever its runs are.
  const { round, comes } = ofAll({ maxProcesses: 3 });
  for (let i = 0; i < 8; i++) comes("hostile", 1000);
  assert.equal(round.running("hostile"), 5);
  assert.ok(comes("neighbour", 1440) !== undefined);
});

test("a run that has room goes past those that have none, and one of these gets its turn after `maxRuns` others", () => {
  const { round, comes, ends } = ofAll({ maxProcesses: 1, maxRuns: 6 });
  for (const tenant of ["a", "b", "c"]) comes(tenant, 600);
  assert.equal(comes("large", 2048), undefined);
  // The next one comes before one ends: there is never room for the large one.
  let past = 0;
  for (const tenant of ["a", "b", "c", "a", "b", "c", "a", "b"]) {
    if (comes(tenant, 600) === undefined) break;
    past++;
    ends(tenant);
  }
  assert.equal(past, 6);
  assert.equal(round.keptAt.length, 1);
  // The last of these waits now, though there is room for it.
  assert.equal(round.running("large"), 0);
  ends("a");
  assert.equal(round.running("large"), 1);
  ends("b");
  assert.equal(round.waiting.length, 0, "and the one behind it goes on too");
});

test("one process at a time is kept for a large run, and `maxRuns` others start before the next is", () => {
  const { round, comes, ends } = ofAll({ maxProcesses: 2, maxRuns: 6 });
  const small = ["a", "b", "c", "d"];
  const large = ["x", "y", "z"];
  for (const tenant of small) comes(tenant, 1600);
  for (const tenant of large) assert.equal(comes(tenant, 2048), undefined);
  const { keptAt, started } = round;
  for (let i = 0; i < 60; i++) {
    const tenant = small[i % 4]!;
    comes(tenant, 1600);
    // A run ends only when the next one of its tenant is there.
    if (round.running(tenant) > 0) ends(tenant);
    for (const tenant of large) {
      if (round.running(tenant) === 0) continue;
      ends(tenant);
      comes(tenant, 2048);
    }
  }
  assert.ok(keptAt.length > 3, `kept ${keptAt.length} times`);
  for (const [i, at] of keptAt.entries()) assert.ok(at - (keptAt[i - 1] ?? started) >= 6, `the starts before each time: ${started}, ${keptAt}`);
});

test("the process that is kept is the one to have room first", () => {
  /** Which of two processes is kept for a run of so much, once `prepare` has said when their runs end. */
  const kept = (each: number, runs: number, prepare: (first: Process, second: Process) => void) => {
    const { round, comes, settle } = ofAll({ maxProcesses: 2, maxRuns: 6 });
    for (let i = 0; i < 2 * runs; i++) comes(`${i}`, each);
    const [first, second] = round.processes as [Process, Process];
    for (const process of round.processes) process.isReady = true;
    prepare(first, second);
    comes("large", each);
    // Small ones that end at once.
    for (let i = 0; i < 6; i++) {
      const process = comes("small", 8)!;
      round.leavePlace(process.runs.at(-1)!, process);
      settle();
    }
    assert.equal(round.keptAt.length, 1);
    return round.processes.indexOf(round.turns.kept!.process!);
  };
  const stop = (run: Run | undefined, at: number) => (run!.stoppedAt = at);
  // The only run of the second was cancelled.
  assert.equal(kept(2000, 1, (_, { runs }) => stop(runs[0], 20)), 1);
  // One of two has to end, whichever came first.
  assert.equal(kept(1700, 2, ({ runs: [first] }, { runs: [, last] }) => (stop(first, 50), stop(last, 20))), 1);
  // Those in the first have not begun.
  assert.equal(kept(2000, 1, (first, { runs }) => ((first.isReady = false), (runs[0]!.startedAt = 10))), 1);
});

test("a run with room goes past as many without as a step looks at", () => {
  for (const [without, isPast] of [[99, true], [100, false]] as const) {
    const { round, comes } = ofAll({ maxProcesses: 1 });
    comes("a", 1700);
    for (let i = 0; i < without; i++) assert.equal(comes(`t${i}`, 2048), undefined);
    const run = { ...round.waiting[0]!, order: round.came++, request: { tenant: "small", limits: { heapMiB: 8, wallMs: 1000 } } };
    round.turns.wait(run);
    const step = nextStep(round.rules, round.turns, new Set(round.processes));
    assert.equal(step !== undefined && "tenant" in step && step.tenant.name === "small", isPast, `behind ${without}`);
  }
});

test("a tenant whose turn it is keeps it when its process is gone, and `maxRuns` others start before the next one's", () => {
  for (const isLost of [true, false]) {
    const { round, comes, ends, settle } = ofAll({ maxProcesses: 1, maxRuns: 3 });
    comes("a", 1700);
    for (const tenant of ["x", "y"]) comes(tenant, 2048);
    const pass = (count: number) => {
      for (let i = 0; i < count; i++) {
        assert.ok(comes("small", 8) !== undefined);
        ends("small");
      }
    };
    pass(3);
    const { process } = round.turns.kept!;
    if (isLost) round.lose(process!);
    else round.end(process!);
    settle();
    while (round.running("x") === 0) round.happen(Infinity), settle();
    assert.equal(round.turns.kept, undefined);
    assert.ok(comes("b", 128) !== undefined, "nothing is kept for y yet");
    ends("b");
    assert.equal(round.running("y"), 0);
    pass(2);
    assert.equal(round.turns.kept!.tenant.name, "y");
  }
});

test("if the kept process is gone, the next one is kept for the same tenant, whoever is ahead of it", () => {
  const { round, comes } = ofAll({ maxProcesses: 1 });
  comes("a", 1700);
  for (const tenant of ["y", "x"]) comes(tenant, 2048);
  round.turns.kept = { tenant: round.turns.tenants.get("x")!, process: undefined };
  const step = nextStep(round.rules, round.turns, new Set(round.processes));
  assert.ok(step !== undefined && "keep" in step);
  assert.deepEqual([step.keep.tenant.name, step.keep.process], ["x", round.processes[0]]);
});

test("a process stays kept if the run after the one it is kept for is cancelled", () => {
  const { round, comes, ends } = ofAll({ maxProcesses: 1, maxRuns: 6 });
  comes("a", 1700);
  for (let i = 0; i < 2; i++) comes("large", 2048);
  for (let i = 0; i < 6; i++) {
    comes("small", 8);
    ends("small");
  }
  const { kept } = round.turns;
  assert.equal(kept?.tenant.name, "large");
  round.cancel(round.waiting.at(-1)!);
  assert.equal(round.turns.kept, kept);
});

test("the run that a process is kept for gets it, however many ahead of it have no room", () => {
  const many = Array.from({ length: MOST_WITHOUT_ROOM + 1 }, (_, i) => `t${i}`);
  const rules = { maxRuns: 128, maxRunsPerTenant: 1, maxProcesses: 1, shared: true };
  // Each of them has a run in a process that takes no more. Its next one waits for that and not for heap.
  const places = Array.from({ length: 11 }, (_, i) => ({ runs: many.slice(10 * i, 10 * i + 10), is: "leaving" as const }));
  const { round, comes, ends } = scene(rules, places);
  for (const tenant of many) assert.equal(comes(tenant, 0, 0, 2048), undefined);
  comes("a", 0, 0, 1700);
  assert.equal(comes("large", 0, 0, 2048), undefined);
  for (let i = 0; i < rules.maxRuns; i++) {
    comes("small", 0, 0, 8);
    ends("small");
  }
  assert.equal(round.turns.kept?.tenant.name, "large");
  for (const tenant of many) ends(tenant);
  assert.equal(round.running("large"), 0);
  // Now all of them wait for heap, and are ahead of it.
  ends("a");
  assert.equal(round.running("large"), 1);
  ends("large");
  assert.equal(round.running(many[0]!), 1, "and the others go on after it");
});

test("a run that is cancelled when a process is kept for it does not make the next one come sooner", () => {
  const { round, comes, ends } = ofAll({ maxProcesses: 1, maxRuns: 6 });
  comes("a", 1700);
  for (const tenant of ["x", "y"]) assert.equal(comes(tenant, 2048), undefined);
  const pass = (count: number) => {
    for (let i = 0; i < count; i++) {
      assert.ok(comes("small", 8) !== undefined);
      ends("small");
    }
  };
  pass(6);
  assert.equal(round.turns.kept?.tenant.name, "x");
  round.cancel(round.waiting.find(({ request }) => request.tenant === "x")!);
  pass(6);
  assert.equal(round.turns.kept?.tenant.name, "y");
});

test("a tenant that cancels each run that a process is kept for does not keep the next tenant waiting", () => {
  const { round, comes, ends } = ofAll({ maxProcesses: 1, maxRuns: 6 });
  comes("a", 1700);
  for (let i = 0; i < 3; i++) assert.equal(comes("x", 2048), undefined);
  assert.equal(comes("n", 2048), undefined);
  const order: string[] = [];
  for (let i = 0; i < 3 * 6; i++) {
    assert.ok(comes("small", 8) !== undefined);
    ends("small");
    const { kept } = round.turns;
    if (kept === undefined) continue;
    order.push(kept.tenant.name);
    round.cancel(kept.tenant.next!);
  }
  assert.deepEqual(order, ["x", "n", "x"]);
});

test("where one tenant may have half, its runs in processes that take no more do not count", () => {
  for (const is of ["leaving", "worn out"] as const) {
    const rules = { maxRuns: 32, maxRunsPerTenant: 8, maxProcesses: 1, shared: true };
    const { round, comes } = scene(rules, [{ runs: ["n", "n", "n", "n", "n"], is }]);
    for (let i = 0; i < 6; i++) comes("n", 0, 0, 600);
    assert.equal(round.running("n"), 5 + 2, is);
  }
});

test("a run that gets a process of its own waits for no heap", () => {
  const { round, comes, settle } = ofAll({ maxProcesses: 1 });
  for (const tenant of ["a", "b"]) comes(tenant, 1700);
  assert.equal(comes("c", 1700), undefined);
  const run = { ...round.waiting[0]!, order: round.came++, request: { tenant: "d", limits: { heapMiB: 1700, wallMs: LONGEST } }, handed: 2 };
  round.queue(run);
  settle();
  assert.ok(round.processes.some(({ isForOne, runs }) => isForOne && runs.includes(run)));
  assert.equal(round.running("c"), 0);
});

test("a run that found no room goes on at once, and others go round that process only while there may be another", () => {
  for (const [maxProcesses, isForOne] of [[64, false], [1, true]] as const) {
    const { round, comes, ends, settle } = ofAll({ maxProcesses });
    const full = comes("wastes", 900)!;
    for (const tenant of ["a", "b"]) assert.equal(comes(tenant, 128), full);
    const [, , b] = full.runs as [Run, Run, Run];
    round.sendAway(full, [b]);
    settle();
    const next = round.processes.find(({ runs }) => runs.includes(b))!;
    assert.ok(next !== full && next.isForOne === isForOne);
    // It may have room for this one, or the program with too much may have it no more. Nobody waits to find out.
    assert.equal(comes("c", 128), isForOne ? full : next);
    // Another end says nothing of that program.
    ends("a");
    assert.equal(comes("d", 128), isForOne ? full : next);
    ends("wastes");
    assert.equal(comes("e", 128), full);
  }
});

test("a run that found no room is not sent back there, whichever of them came first", () => {
  const { round, comes, settle } = ofAll({ maxProcesses: 64 });
  const full = comes("a", 500)!;
  // It has begun before the first, and has more than counts.
  assert.equal(comes("wastes", 900), full);
  assert.equal(comes("c", 500), full);
  const [a, wastes, c] = full.runs as [Run, Run, Run];
  for (const run of [c, a]) {
    round.sendAway(full, [run]);
    settle();
    assert.ok(full.isFull);
  }
  assert.deepEqual([full.runs, a.handed, c.handed], [[wastes], 2, 2]);
  assert.notEqual(comes("d", 128), full);
});

test("a run that found no room waits for nobody if the only other idle process is kept for another tenant", () => {
  const rules = { maxRuns: 3, maxRunsPerTenant: 1, maxProcesses: 2, shared: true };
  const { round, all } = scene(rules, [{ runs: ["a"] }, { runs: ["b"] }, ...["x", "y"].map((tenant) => ({ runs: [tenant], is: "for one" as const }))]);
  const [had, kept] = all as [Process, Process];
  const [run] = had.runs as [Run];
  for (const process of [had, kept]) round.leavePlace(process.runs[0]!, process);
  // As many as there may be, and those for one run alone have theirs.
  round.queue({ ...run, handed: 1, foundNoRoom: true, noRoomIn: had.number });
  round.queue({ ...run, order: round.came++, request: { ...run.request, tenant: "large" } });
  round.turns.kept = { tenant: round.turns.tenants.get("large")!, process: kept };
  const step = nextStep(round.rules, round.turns, new Set(round.processes));
  assert.ok(step !== undefined && "tenant" in step);
  assert.deepEqual([step.tenant.name, step.isAlone, step.instead?.idle], ["a", true, true]);
});

test("while a tenant has more than counts, no run of others waits for its programs", () => {
  const { round, comes, ends, settle } = ofAll({ maxProcesses: 1 });
  const full = comes("wastes", 900)!;
  for (let i = 0; i < 50; i++) {
    // Each time one more of its own finds no room, and takes the mark along.
    assert.equal(comes("wastes", 700), full);
    round.sendAway(full, [full.runs.at(-1)!]);
    settle();
    assert.ok(full.isFull && round.waiting.length === 0);
    assert.equal(comes("n", 128), full);
    // Whether that has room or not.
    if (i % 2 === 0) {
      round.sendAway(full, [full.runs.at(-1)!]);
      settle();
    }
    assert.equal(round.running("n"), 1);
    for (const tenant of ["n", "wastes"]) {
      const process = round.processes.find(({ runs }) => runs.some(({ request }) => request.tenant === tenant && request.limits.heapMiB !== 900))!;
      round.leavePlace(process.runs.at(-1)!, process);
    }
    settle();
  }
  ends("wastes");
});

test("a run that found no room takes the place of a process that ends if there may be no more", () => {
  const rules = { maxRuns: 3, maxRunsPerTenant: 3, maxProcesses: 1, shared: true };
  const { round, all, comes, settle } = scene(rules, [{ runs: ["a", "b"] }, ...["x", "y", "z"].map((tenant) => ({ runs: [tenant], is: "for one" as const }))]);
  const [open, ...others] = all as [Process, ...Process[]];
  for (const process of others) round.leavePlace(process.runs[0]!, process);
  const [, run] = open.runs as [Run, Run];
  round.sendAway(open, [run]);
  settle();
  const own = round.processes.find(({ runs }) => runs.includes(run))!;
  assert.ok(own.isForOne && others.some(({ successor }) => successor === own));
  assert.equal(comes("c"), open, "and one that has not been sent away asks there");
});

test("a run that found no room beside others of its tenant has a process of its own at once, and those after it ask there", () => {
  const { all: [own], round, comes, settle } = scene({ maxRuns: 32, maxRunsPerTenant: 8, maxProcesses: 64, shared: false }, [{ runs: ["a", "a", "a"] }]);
  const [, , run] = own!.runs as [Run, Run, Run];
  round.sendAway(own!, [run]);
  settle();
  assert.ok(round.processes.some(({ isForOne, runs }) => isForOne && runs.includes(run)));
  assert.ok(own!.isFull);
  assert.equal(comes("a"), own);
});

test("a tenant whose runs are sent away again and again costs its neighbours one idle process for each it has at a time", () => {
  const rules = { maxRuns: 4, maxRunsPerTenant: 3, maxProcesses: 8, shared: false };
  const { all, round, comes, settle } = scene(rules, ["h", ..."abcdefg"].map((tenant) => ({ runs: [tenant] })));
  const [full, ...others] = all as [Process, ...Process[]];
  for (const process of others) round.leavePlace(process.runs[0]!, process);
  for (let i = 0; i < 50; i++) {
    for (let j = 0; j < 2; j++) assert.equal(comes("h"), full);
    for (const run of full.runs.slice(1)) round.sendAway(full, [run]);
    settle();
    const own = round.processes.filter(({ isForOne, isEnding }) => isForOne && !isEnding);
    assert.equal(own.length, 2, "each has one at once, and its tenant no more than it may have runs");
    for (const process of own) round.leavePlace(process.runs[0]!, process);
    while (round.processes.some(({ isEnding }) => isEnding)) round.happen(Infinity);
  }
  assert.equal(others.filter((process) => !round.processes.includes(process)).length, 2);
});

test("a run that was sent away waits behind nobody, however many need a process or have no room", () => {
  for (const shared of [false, true]) {
    for (const others of [0, 1, 4, 150]) {
      const { all, round, comes, settle } = scene({ maxRuns: 32, maxRunsPerTenant: 8, maxProcesses: 1, shared }, [{ runs: ["a", "a", "a"] }]);
      const [full] = all as [Process];
      const run = full.runs[2]!;
      for (let i = 0; i < others; i++) assert.equal(comes(`s${i}`, 0, 0, HEAP - 48), undefined);
      round.sendAway(full, [run]);
      settle();
      const own = round.processes.find(({ runs }) => runs.includes(run));
      assert.ok(own?.isForOne, `behind ${others}, ${shared ? "in processes of all" : "each with their own"}`);
    }
  }
});

test("a run that was sent away does not wait for others of its tenant that hold their half", () => {
  const { round, comes, settle } = ofAll({ maxProcesses: 1 });
  const full = comes("a", 900)!;
  assert.equal(comes("b", 900), full);
  const run = full.runs[0]!;
  // Its place goes to another one of its tenant that came before.
  round.sendAway(full, [run]);
  const other = { ...run, order: -1, foundNoRoom: false, handed: 0 };
  round.queue(other);
  settle();
  assert.ok(full.runs.includes(other));
  assert.ok(round.processes.some(({ isForOne, runs }) => isForOne && runs.includes(run)));
});

test("a run that was sent away gets no more than its tenant's half in processes of all, also where one has room", () => {
  const { round, comes, settle } = ofAll({ maxProcesses: 2 });
  const full = comes("a", 1700)!;
  assert.equal(comes("b", 1700), full);
  const second = comes("c", 128)!;
  assert.notEqual(second, full);
  const request = { tenant: "a", limits: { heapMiB: 1900, wallMs: LONGEST } };
  const run = { ...full.runs[0]!, order: round.came++, handed: 1, foundNoRoom: true, request };
  round.queue(run);
  settle();
  assert.ok(round.processes.some(({ isForOne, runs }) => isForOne && runs.includes(run)));
});

test("nobody waits for the runs in processes that take no more, however many tenants hold however many", () => {
  for (const shared of [false, true]) {
    for (const maxProcesses of [1, 2, 7, 8]) {
      for (const is of ["leaving", "worn out", "for one"] as const) {
        const rules = { maxRuns: 8, maxRunsPerTenant: 7, maxProcesses, shared };
        // One tenant holds all it can, and then many together.
        for (const tenants of ["aaaaaaa", "abcdefg"]) {
          const { round, comes } = scene(rules, [...tenants].map((tenant) => ({ runs: [tenant], is })));
          assert.ok(comes("x") !== undefined, JSON.stringify({ ...rules, is, tenants }));
          assert.ok(round.processes.length <= 9);
        }
      }
    }
  }
});

test("programs that did not stop count for their tenant until they are gone, and for nobody else", () => {
  for (const shared of [false, true]) {
    for (const maxProcesses of [1, 2, 9]) {
      const rules = { maxRuns: 3, maxRunsPerTenant: 3, maxProcesses, shared };
      const { round, all: [process], comes } = scene(rules, [{ runs: ["a", "a", "a", "b"], is: "leaving" }]);
      const [first, second, third] = process!.runs as [Run, Run, Run];
      for (const run of [first, second, third]) round.leavePlace(run, process!, "does not stop");
      // `b` still runs there, and all that `a` has is lost.
      assert.equal(comes("a"), undefined);
      assert.ok(comes("x") !== undefined && comes("x") !== undefined, "the places of `maxRuns` are free");
      assert.equal(comes("x"), undefined, "and there are three");
      round.leavePlace(process!.runs[0]!, process!);
      round.settle();
      assert.equal(round.running("a"), 3, "until the process is gone");
      round.lose(process!);
      round.settle();
      assert.equal(round.running("a"), 0, "the third `x` is ahead");
      assert.ok(round.turns.tenants.has("a"));
    }
  }
});

test("a run that two processes have handed back gets one of its own, and the others go on in theirs", () => {
  for (const shared of [false, true]) {
    const rules = { maxRuns: 4, maxRunsPerTenant: 4, maxProcesses: 1, shared };
    const { all, comes, round } = scene(rules, [{ runs: ["a"] }]);
    assert.equal(comes("a", 1), all[0], "handed back once");
    const own = comes("a", 2);
    assert.ok(own !== undefined && own !== all[0] && own.isForOne);
    assert.equal(comes("a"), all[0]);
    assert.deepEqual([own.runs.length, all[0]!.runs.length, round.processes.length], [1, 3, 2]);
  }
});

test("processes that never were up do not count toward a process of its own", () => {
  const { all, comes } = scene({ maxRuns: 4, maxRunsPerTenant: 4, maxProcesses: 1, shared: false }, [{ runs: ["a"] }]);
  assert.equal(comes("a", 2, 2), all[0], "no program had it given back");
  assert.equal(comes("a", 3, 2), all[0], "one had");
  assert.ok(comes("a", 3, 1)!.isForOne);
});

test("a run that is to have a process of its own never goes beside others, and holds no process back", () => {
  const rules = { maxRuns: 8, maxRunsPerTenant: 2, maxProcesses: 1, shared: false };
  const one = scene(rules, [{ runs: ["a"], is: "starting" }]);
  // `b` is promised the only process, and nothing is left for `c` and those behind it.
  for (const tenant of ["b", "c"]) assert.equal(one.comes(tenant), undefined);
  assert.ok(one.comes("a", 2)?.isForOne);
  // `x` waits for the process of `a`, which is at its maximum and needs that one no more. So `c` keeps its own.
  const two = scene({ ...rules, maxProcesses: 2 }, [{ runs: ["a", "a"] }, { runs: ["c"] }]);
  assert.equal(two.comes("a", 2), undefined);
  assert.equal(two.comes("x"), undefined);
  assert.equal(two.comes("c"), two.all[1]);
});

test("a run that is to have a process of its own waits for that also where its tenant has one that starts", () => {
  const rules = { maxRuns: 2, maxRunsPerTenant: 2, maxProcesses: 3, shared: false };
  const { round, all, comes, ends, settle } = scene(rules, [{ runs: ["a", "a"] }, { runs: ["b", "b"] }, { runs: ["x"], is: "starting" }]);
  const [a, b, x] = all as [Process, Process, Process];
  // Their tenants are at their maximum, ahead in line, and need their processes again in a moment.
  for (const process of [a, b]) for (const run of [...process.runs]) round.leavePlace(run, process, "makes forms");
  x.readyAt = Infinity;
  for (const tenant of ["a", "b"]) assert.equal(comes(tenant), undefined);
  assert.equal(comes("x", 2), undefined);
  // The next run of `a` is ahead, and with that there are as many as may be.
  round.lose(a);
  settle();
  ends("a");
  assert.equal(x.runs.length, 1);
  assert.ok(round.processes.some(({ isForOne, runs }) => isForOne && runs[0]!.request.tenant === "x"));
});

test("one that has worn out a process of all is alone from then on, until that process is gone", () => {
  const rules = { maxRuns: 8, maxRunsPerTenant: 3, maxProcesses: 1, shared: true };
  const { all: [worn], comes, round } = scene(rules, [{ runs: ["a", "b"] }]);
  round.wearOut(worn!, "a");
  const shared = comes("c")!;
  assert.ok(shared !== worn && !shared.isForOne);
  const own = [comes("a")!, comes("a")!];
  for (const process of own) assert.ok(process.isForOne && process.runs.length === 1);
  assert.equal(comes("a"), undefined, "it is at its maximum");
  for (const tenant of ["b", "c", "d"]) assert.equal(comes(tenant), shared, "and nobody waits because of that");
  // Its own run in the worn-out one ends, and that of its neighbour goes on.
  round.leavePlace(worn!.runs[0]!, worn!);
  round.settle();
  const last = round.processes.at(-1)!;
  assert.ok(last.isForOne && last.runs[0]!.request.tenant === "a");
  // However the process is gone.
  round.lose(worn!);
  round.lose(own[0]!);
  assert.equal(comes("a"), shared);
});

test("where all processes are at work, one that has worn one out waits for its own runs, and its neighbours do not", () => {
  // As many as there may be: the worn-out one, the one of all, and those of `a` alone.
  const rules = { maxRuns: 4, maxRunsPerTenant: 2, maxProcesses: 1, shared: true };
  const { all: [worn], comes, round } = scene(rules, [{ runs: ["b"] }]);
  round.wearOut(worn!, "a");
  const own = [comes("a")!, comes("a")!];
  assert.equal(comes("a"), undefined);
  const shared = comes("c")!;
  assert.ok(!shared.isForOne);
  assert.equal(comes("d"), undefined, "there are `maxRuns`");
  round.leavePlace(own[0]!.runs[0]!, own[0]!);
  round.settle();
  assert.deepEqual(shared.runs.map(({ request }) => request.tenant), ["c"], "`a` has waited for longer, and is below its maximum now");
  round.leavePlace(own[1]!.runs[0]!, own[1]!);
  round.settle();
  assert.deepEqual(shared.runs.map(({ request }) => request.tenant), ["c", "d"]);
  assert.ok(round.processes.filter(({ successor }) => successor === undefined).length <= 5);
});

test("nobody waits until the process of a run alone is gone", () => {
  const { all: [worn], comes, round } = scene({ maxRuns: 6, maxRunsPerTenant: 1, maxProcesses: 1, shared: true }, [{ runs: ["b"] }]);
  round.wearOut(worn!, "a");
  const own = comes("a")!;
  round.leavePlace(own.runs[0]!, own);
  assert.ok(own.isForOne && own.isEnding);
  assert.ok(comes("c") !== undefined);
  assert.equal(own.successor, undefined, "`c` waits for its end");
  // Nor where another one has to be gone first, whichever came first.
  for (const order of [["a", "c"], ["c", "a"]]) {
    const { all: [worn], comes, round } = scene({ maxRuns: 6, maxRunsPerTenant: 1, maxProcesses: 1, shared: true }, [{ runs: ["b"] }]);
    round.wearOut(worn!, "a");
    for (const tenant of order) comes(tenant);
    const [own, shared] = [true, false].map((isForOne) => round.processes.find((one) => one !== worn && one.isForOne === isForOne)!) as [Process, Process];
    for (const process of [own, shared]) round.leavePlace(process.runs[0]!, process);
    round.end(shared);
    const next = comes("d");
    assert.ok(next !== undefined);
    assert.deepEqual([own.successor === undefined, shared.successor === next], [true, true]);
  }
});

test("nobody waits for the end of a process that was the spare one and never was up", () => {
  for (const isBeside of [true, false]) {
    const rules = { maxRuns: 1, maxRunsPerTenant: 1, maxProcesses: 2, shared: false };
    const { all: [, old], comes, round } = scene(rules, [{ runs: ["a"] }, { runs: ["b"] }]);
    for (const process of [...round.processes]) round.leavePlace(process.runs[0]!, process);
    round.end(old!);
    old!.isBeside = isBeside;
    const next = comes("c");
    assert.ok(next !== undefined);
    assert.equal(old!.successor, isBeside ? undefined : next);
  }
});

test("each of several can wear out one process of all, and no more while that is there", () => {
  const { comes, round } = scene({ maxRuns: 8, maxRunsPerTenant: 2, maxProcesses: 1, shared: true }, []);
  const all = ["a", "b", "c"];
  for (const by of all) {
    // The run of a neighbour holds the process when that of `by` has ended.
    const process = comes(`beside ${by}`)!;
    assert.equal(comes(by), process);
    round.wearOut(process, by);
    round.leavePlace(process.runs[1]!, process);
    round.settle();
  }
  const open = comes("x")!;
  for (const by of all) {
    const own = comes(by)!;
    assert.ok(own.isForOne);
    round.lose(own);
  }
  assert.equal(open.runs.length, 1);
  assert.equal(round.processes.length, 4);
});

test("a tenant at its maximum with runs elsewhere does not keep its idle process from others", () => {
  const rules = { maxRuns: 4, maxRunsPerTenant: 1, maxProcesses: 1, shared: false };
  const { all, comes, round } = scene(rules, [{ runs: ["a"], is: "for one" }, { runs: ["a"] }]);
  // Its last run there has ended.
  round.leavePlace(all[1]!.runs[0]!, all[1]!);
  assert.equal(comes("a"), undefined);
  assert.ok(comes("x") !== undefined);
  assert.equal(all[1]!.successor?.domain, "x");
});

test("whatever comes and ends: each tenant gets ahead of another one that waits at most once", () => {
  const { ISOTAPE_SEED } = process.env;
  const { count } = cases(100_000);
  let started = 0;
  let kept = 0;
  let keeps = 0;
  let further = 0;
  let sentOn = 0;
  const handedBack = [0, 0, 0];
  for (let seed = Number(ISOTAPE_SEED ?? 1); started < count; seed++) {
    const round = new Round(seed);
    try {
      round.play(100);
    } catch (error) {
      const where = JSON.stringify({ ...round.rules, now: round.now, started: round.started });
      throw new Error(`To see it again: ISOTAPE_SEED=${seed}. ${where}`, { cause: error });
    }
    started += round.started;
    kept += round.kept;
    keeps += round.keptAt.length;
    further += round.further;
    sentOn += round.sentOn;
    round.handedBack.forEach((times, i) => (handedBack[i]! += times));
  }
  assert.ok(handedBack[HANDED_BACK]! > count / 2000, `only ${handedBack[HANDED_BACK]} runs came back twice`);
  assert.ok(kept > count / 1000, `only ${kept} runs were kept from others for what their tenant had left`);
  assert.ok(keeps > count / 5000, `only ${keeps} times a process was kept for a large run`);
  assert.ok(further > count / 1000, `only ${further} further processes of all`);
  assert.ok(sentOn > count / 5000, `only ${sentOn} runs found no room and got a process of their own`);
});

/** What `nextStep` looks at, for tenants with some runs each. */
function looks(rules: Rules, tenants: number, runsEach: number, prepare: (turns: Turns<Run, Process>, make: Make) => Process[]) {
  const turns = new Turns<Run, Process>();
  let came = 0;
  const make: Make = (tenant, heapMiB = 128) => {
    const request = { tenant, limits: { heapMiB, wallMs: 1000 } };
    return { order: came++, request, startedAt: 0, stoppedAt: Infinity, endsAt: Infinity, handed: 0, neverUp: 0, foundNoRoom: false };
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
  const { tenants: all, open, marked, separated, running, starts, kept, keptUntil } = turns;
  const waiting = { line: note(turns.line, "tenants"), sentAway: note(turns.sentAway, "tenants"), tenants: all, open, marked, separated, running, starts, kept, keptUntil };
  heapLooks = 0;
  const step = nextStep(rules, waiting, note(new Set(processes), "processes"));
  assert.ok(step === undefined || "tenant" in step);
  return { step, ...seen };
}

type Make = (tenant: string, heapMiB?: number) => Run;

/**
 * The rounds above come to few of the states there can be: some take a dozen ends and answers in one order. So here is any
 * state that keeps the bounds, whether a round comes to it or not, and the same checks of each step from there.
 */
test("whatever state the processes of all are in, no run waits that could start", () => {
  const { ISOTAPE_SEED } = process.env;
  const { count } = cases(20_000);
  const first = Number(ISOTAPE_SEED ?? 1);
  let sentAway = 0;
  let atBound = 0;
  for (let seed = first; seed < first + count; seed++) {
    const random = new Random(seed);
    const rules = { maxRuns: 1 + random.below(5), maxRunsPerTenant: 1 + random.below(3), maxProcesses: 1 + random.below(4), shared: true };
    const most = Math.max(rules.maxProcesses, rules.maxRuns + 1);
    const processes: { runs: string[]; is?: "worn out" | "for one" }[] = [];
    // Each of these has a tenant that has nothing else. One that takes no more runs has one, or it would be ended.
    let atWork = 0;
    const open = 1 + random.below(rules.maxProcesses);
    for (let i = 0; i < open; i++) processes.push({ runs: random.below(2) === 0 && atWork < rules.maxRuns ? [`w${atWork++}`] : [] });
    while (processes.length < most && atWork < rules.maxRuns && random.below(6) > 0) processes.push({ runs: [`w${atWork++}`], is: random.pick(["worn out", "for one"]) });
    const { round, all, settle } = scene(rules, processes);
    const takes = all.slice(0, open);
    // Those at work in them leave room, or none.
    for (const { runs } of takes) for (const run of runs) (run.request.limits as { heapMiB: number }).heapMiB = random.pick([300, HEAP - 48]);
    for (let i = 1 + random.below(4); i > 0; i--) {
      const isSentAway = random.below(2) === 0;
      const request = { tenant: `t${random.below(3)}`, limits: { heapMiB: random.pick([300, 2000, HEAP - 48]), wallMs: LONGEST } };
      const noRoomIn = isSentAway ? random.pick(takes).number : undefined;
      round.queue({ order: round.came++, request, startedAt: 0, stoppedAt: Infinity, endsAt: Infinity, handed: Number(isSentAway), neverUp: 0, foundNoRoom: isSentAway, ...(noRoomIn !== undefined && { noRoomIn }) });
    }
    const waits = [...round.turns.line];
    const tenant = random.pick(waits);
    if (random.below(2) === 0 && !tenant.next!.foundNoRoom) {
      round.turns.kept = { tenant, process: random.pick(takes) };
      round.turnOf = tenant.name;
    }
    sentAway += Number(waits.some(({ next }) => next!.foundNoRoom));
    atBound += Number(all.length === most && atWork < rules.maxRuns);
    try {
      settle();
    } catch (error) {
      throw new Error(`To see it again: ISOTAPE_SEED=${seed}. ${JSON.stringify(rules)}`, { cause: error });
    }
  }
  assert.ok(sentAway > count / 4, `a run was sent away in only ${sentAway} of them`);
  assert.ok(atBound > count / 20, `only ${atBound} had as many processes as there may be, and a place for a run`);
});

test("idle processes go by the last turn, then the longest idle, then the first in the pool", () => {
  const rules = { maxRuns: 3, maxRunsPerTenant: 2, maxProcesses: 3, shared: false };
  const choose = (behind: string) => {
    const { step } = looks(rules, 0, 0, (turns, make) => {
      for (const name of "x" + behind) turns.wait(make(name));
      const all = [new Process("a", 2, 0), new Process("b", 1, 0), new Process("c", 1, 0)];
      for (const process of all) {
        process.isReady = true;
        turns.opens(process);
      }
      return all;
    });
    assert.equal(step?.tenant.name, "x");
    return step.instead?.domain;
  };
  assert.equal(choose(""), "b");
  assert.equal(choose("b"), "c");
  assert.equal(choose("bc"), "a");
  assert.equal(choose("bca"), "a");
  assert.equal(choose("abc"), "c");
});

test("one new tenant compares idle ages at most once per process after the first", () => {
  const rules = { maxRuns: 8, maxRunsPerTenant: 2, maxProcesses: 64, shared: false };
  let reads = 0;
  const { step, processes } = looks(rules, 1, 1, (turns) => Array.from({ length: rules.maxProcesses }, (_, i) => {
    const process = new Process(String(i), 0, 0);
    process.isReady = true;
    turns.opens(process);
    // Alternate two tied groups. The second process is the first of the older group.
    const since = (i + 1) % 2;
    Object.defineProperty(process, "idleSince", {
      get() {
        reads++;
        return since;
      },
    });
    return process;
  }));
  assert.equal(step?.instead?.domain, "1");
  assert.equal(processes, rules.maxProcesses);
  assert.ok(reads <= 2 * (processes - 1), `${reads} looks at when processes became idle`);
});

test("an idle process making forms for one ahead stays while busy processes are promised in turn", () => {
  const rules = { maxRuns: 5, maxRunsPerTenant: 2, maxProcesses: 3, shared: false };
  const { round, all, comes } = scene(rules, [{ runs: ["a", "a"] }, { runs: ["c"], is: "starting" }, { runs: ["b"] }]);
  const [idle, starting] = all;
  for (const run of [...idle.runs]) round.leavePlace(run, idle, "makes forms");
  assert.equal(comes("a"), undefined);
  assert.equal(comes("x"), undefined);
  assert.equal(comes("b"), undefined, "the ready process is promised first");
  assert.equal(comes("y"), undefined);
  assert.equal(comes("c"), starting, "its second run can still go beside its first");
  assert.equal(idle.successor, undefined);
});

test("a step costs the same however many runs and tenants wait, and next to nothing if none does", () => {
  const rules = { maxRuns: 32, maxRunsPerTenant: 4, maxProcesses: 8, shared: false };
  /** Each of so many tenants has a process, with so many runs at work. The first ones, or others than those that wait. */
  const busy = (count: number, each: number, heapMiB?: number, name = "t") => (turns: Turns<Run, Process>, make: Make) =>
    Array.from({ length: count }, (_, i) => {
      const process = new Process(`${name}${i}`, 0, 0);
      process.isReady = true;
      turns.opens(process);
      for (let j = 0; j < each; j++) {
        const run = make(process.domain, heapMiB);
        turns.wait(run);
        turns.started(run);
        process.runs.push(run);
      }
      return process;
    });
  /** The same, and all take runs of all. */
  const ofAll = (count: number, each: number, heapMiB?: number) => (turns: Turns<Run, Process>, make: Make) => {
    const processes = busy(count, each, heapMiB)(turns, make);
    turns.open.set("", processes);
    return processes;
  };
  // The usual one: its process is idle, and nobody else waits.
  const { step, ...seen } = looks(rules, 1, 1, busy(8, 0));
  assert.equal(step?.tenant.name, "t0");
  assert.deepEqual(seen, { tenants: 1, processes: 0 });
  // A new tenant, and there may be more processes.
  const { step: first, ...few } = looks(rules, 1, 1, busy(7, 0, undefined, "idle"));
  assert.equal(first?.tenant.name, "t0");
  assert.deepEqual(few, { tenants: 1, processes: 0 });
  // The same where all have the same processes: only the oldest is asked.
  const { step: among, ...one } = looks({ ...rules, shared: true }, 1, 1, ofAll(8, 1));
  assert.equal(among?.tenant.name, "t0");
  assert.deepEqual({ ...one, heapLooks }, { tenants: 1, processes: 0, heapLooks: 1 });
  const most: [string, Rules, Parameters<typeof looks>[3], number, number][] = [
    ["no place is free", rules, busy(8, 4), 0, 0],
    ["all processes are busy", rules, busy(8, 1, undefined, "busy"), 8 + 1, 8],
    ["tenants are at their maximum", { ...rules, maxRuns: 1000 }, busy(8, 4), 8 + 1, 8],
    ["no heap is left", { ...rules, shared: true, maxRuns: 100 }, ofAll(8, 3, 1100), MOST_WITHOUT_ROOM, 8],
    ["no heap is left, and some are at their maximum", { ...rules, shared: true, maxRuns: 100, maxRunsPerTenant: 3 }, ofAll(8, 3, 1100), 8 + MOST_WITHOUT_ROOM, 8],
  ];
  for (const [what, rules, prepare, tenants, processes] of most) {
    for (const [count, each] of [[20, 1], [20, 500], [10_000, 1]] as const) {
      const seen = looks(rules, count, each, prepare);
      assert.equal(seen.step, undefined, what);
      assert.ok(seen.tenants <= tenants, `${what}, ${count} tenants with ${each}: looks at ${seen.tenants} tenants`);
      assert.ok(seen.processes <= processes, `${what}, ${count} tenants with ${each}: looks at ${seen.processes} processes`);
      assert.ok(heapLooks <= 8, `${what}, ${count} tenants with ${each}: asks ${heapLooks} times for the heap of a process`);
    }
  }
  // Processes that take no more runs cost a look each, and there are never more than `mostProcesses`.
  const leaving = (count: number) => (turns: Turns<Run, Process>, make: Make) => {
    const processes = busy(count, 1, undefined, "leaving")(turns, make);
    for (const process of processes) process.isWornOut = true;
    turns.open.clear();
    return processes;
  };
  for (const shared of [false, true]) {
    const { step, ...seen } = looks({ ...rules, shared }, 10_000, 1, leaving(31));
    assert.equal(step?.tenant.name, "t0");
    assert.deepEqual(seen, { tenants: 1, processes: 31 });
  }
});

import { Line } from "./line.ts";
import { LEAST_HEAP_MIB } from "./options.ts";
import { Separated } from "./separated.ts";
import { numberOf } from "./tenant-number.ts";

/** What all heaps of one process may take together; docs/protocol.md, "Heap". */
const HEAP_MIB = 3584;
/** What V8 may take of it for one run beyond `heapMiB`. */
const HEAP_MARGIN_MIB = 48;
/** So many runs at most have room in one process at a time. The starter counts with the same number: `MOST_RUNS` in starter.rs. */
export const MOST_RUNS_OF_A_PROCESS = Math.floor(HEAP_MIB / (LEAST_HEAP_MIB + HEAP_MARGIN_MIB));
/** How many tenants a step looks at whose next run has no room in any process of all. Those behind them wait. */
export const MOST_WITHOUT_ROOM = 100;
/**
 * So many processes in a row may hand a run back, because programs of other runs made them take no more or had the room it
 * needs. After that it gets one that takes no other run, where nothing can come before it.
 */
export const MOST_HANDED_BACK = 2;

/** What counts of a run here. */
export interface Work {
  /** Lower came earlier. */
  readonly order: number;
  readonly request: {
    readonly tenant: string;
    readonly limits: { readonly heapMiB: number; readonly wallMs: number };
    /** The state it starts from, and what that wastes of the heap. */
    readonly environment?: { readonly wastedMiB: number } | undefined;
  };
  readonly startedAt: number;
  /** When it was cancelled or settled. Its process ends it soon after that. */
  readonly stoppedAt: number;
  /** How many processes it was given to. While it waits, each of them has given it back. */
  readonly handed: number;
  /** How many of them were spare ones that never were up. No program had anything to do with that. */
  readonly neverUp: number;
  /** Whether one of them had no room for it. */
  readonly foundNoRoom: boolean;
  /** The `number` of the last that had none. What is in the way there may be of a program that has ended, and then nothing else here says so. */
  readonly noRoomIn?: number | undefined;
}

/** What counts of a process here. */
export interface Place {
  /** No other one has it, also later. */
  readonly number: number;
  /** Whose runs it takes. */
  readonly domain: string;
  /** Those that have a place in it. */
  readonly runs: Iterable<Work>;
  /** What they take of its heap, as `heapOf` has it. */
  readonly heapMiB: number;
  /**
   * Whether a run found no room there, and one that was there then still goes on. Its programs have more than they count with here, or have left what is free in
   * small pieces: those with many arrays of some 130 KiB can take twice their limit, and many times that if they make these shorter. Only the worker sees that, and nobody hears when they have it no
   * more. So this says where to go last, and is never a reason to wait.
   */
  readonly isFull: boolean;
  /** How many it was ever given. */
  readonly taken: number;
  readonly idle: boolean;
  /** Whether a run that has ended keeps its place among those of its tenant only until compiled forms are made here. */
  readonly makesForms: boolean;
  readonly idleSince: number;
  /** Whether the system has started it, and it has said that it can run programs. */
  readonly isReady: boolean;
  /** Whether it was the spare one and up, and its tenant has got it only now. */
  readonly isJustGiven: boolean;
  /**
   * Whether it takes no more runs: a program in it did not stop, programs have left too much in it, or it was started for
   * one run alone. Those it has go on.
   */
  readonly isLeaving: boolean;
  /** Whether it was started for one run alone. It never has a place in `maxProcesses`. */
  readonly isForOne: boolean;
  /** Whether it is about to be gone. */
  readonly isEnding: boolean;
  /** Whether nobody counts it meanwhile: it was the spare one, and never was up. */
  readonly isBeside: boolean;
  /** The one that is started when this one is gone. */
  readonly successor: object | undefined;
}

export interface Tenant<R> {
  readonly name: string;
  /** Lower is further ahead. */
  readonly turn: number;
  /** Its runs that have a place in a process, and those that have ended and whose threads go on. */
  readonly running: number;
  /** How many runs had started, of all tenants, when it last came to wait with none of its own at work. */
  readonly since: number;
  /** The first of its runs that wait. */
  readonly next: R | undefined;
  /** As `numberOf` has it. */
  readonly number: number;
}

export interface Rules {
  readonly maxRuns: number;
  readonly maxRunsPerTenant: number;
  /** Those that take runs. `mostProcesses` has the bound for all. */
  readonly maxProcesses: number;
  /** Whether all tenants have the same processes. */
  readonly shared: boolean;
  /** Another one than `MOST_WITHOUT_ROOM` is for tests. */
  readonly mostWithoutRoom?: number;
}

/** Whose turn it is to have a process kept: until its next run starts or is withdrawn, whatever becomes of the process. */
export interface Kept<R, P> {
  readonly tenant: Tenant<R>;
  /** It takes no new runs until that one has room there. None if it takes no more at all, and no other one is chosen yet. */
  readonly process: P | undefined;
}

/** A tenant whose next run starts. */
export interface Step<R, P> {
  readonly tenant: Tenant<R>;
  /** The process it goes to. If there is none, it gets a new one. */
  readonly process: P | undefined;
  /** Whether it gets a process that takes no other run. */
  readonly isAlone: boolean;
  /** The process that ends for the new one if there may be no more. That takes its place. */
  readonly instead: P | undefined;
}

/**
 * How many processes there may be with those that take no more runs, beside the spare one. Each of these has a run, or is
 * ended at once. So when a run may start, fewer than `maxRuns` are busy, and at this bound one is idle or about to be gone:
 * nobody ever waits for the runs in a process that is leaving, however long they go on and however often a tenant brings
 * that about.
 */
export function mostProcesses({ maxRuns, maxProcesses }: Rules): number {
  return Math.max(maxProcesses, maxRuns + 1);
}

/** What a run takes of the heap of its process. The worker counts the same: docs/protocol.md, "Heap". */
export function heapOf({ request: { limits, environment } }: Work): number {
  return limits.heapMiB + HEAP_MARGIN_MIB + (environment === undefined ? 0 : environment.wastedMiB);
}

/**
 * What all runs of a tenant may take together in processes that take runs, beyond a first one. Those in others keep no room from anybody. If not every run can have a process of its own, one tenant
 * could hold all there are, and its neighbours would wait for its runs again and again. So it leaves them half.
 */
function mostHeapOf({ maxRuns, maxProcesses }: Rules): number {
  return maxProcesses >= maxRuns ? Infinity : (maxProcesses * HEAP_MIB) / 2;
}

/**
 * When it is idle, but for a few seconds: each of its runs has reached its wall limit then, was cancelled or has ended.
 * Later if a run had to wait in the worker for others: this only compares processes.
 */
export function busyUntil({ runs }: Place): number {
  let until = 0;
  for (const run of runs) until = Math.max(until, overBy(run));
  return until;
}

function overBy({ startedAt, stoppedAt, request }: Work): number {
  return Math.min(startedAt + request.limits.wallMs, stoppedAt);
}

class Member<R extends Work> implements Tenant<R> {
  readonly name: string;
  readonly waiting = new Line<R>();
  turn = 0;
  running = 0;
  since = 0;
  #number: number | undefined;

  constructor(name: string) {
    this.name = name;
  }

  /** Rarely asked for: only while a tenant is marked. */
  get number(): number {
    return (this.#number ??= numberOf(this.name));
  }

  get next(): R | undefined {
    return this.waiting.first;
  }
}

/**
 * Who waits, and whose turn it is. Tenants with a waiting run stand in one line. One joins at the back when its first
 * run begins to wait, and goes to the back again when one of its runs starts, whatever becomes of that. A run that is
 * cancelled while it waits, or cannot be sent, moves it only if a process was kept for that run. Nothing else does.
 */
export class Turns<R extends Work, P extends { readonly domain: string }> {
  /** Also those at their maximum. */
  readonly line = new Line<Member<R>>();
  /** Those of them whose next run is not to wait for others any more, see `isSentAway`. */
  readonly sentAway = new Line<Member<R>>();
  /** Those with a run, waiting or not. */
  readonly tenants = new Map<string, Member<R>>();
  /** The processes that take runs, by whose, the oldest first. A tenant with processes of its own has one at a time. */
  readonly open = new Map<string, P[]>();
  /**
   * The numbers of those whose programs have worn out a process of all tenants that is still there. Meanwhile none of their
   * runs goes to any process of all, and each gets one that takes no other. So a tenant can have worn out only those that
   * were open to it before: mostly one, and more where the runs of all need several. That goes by what programs have left
   * and not by who meant to, so it must cost no more than time: for each run the start of a process, and compiling anew.
   */
  marked: ReadonlySet<number> = new Set();
  /** The same goes for their runs, for a while. */
  readonly separated = new Separated();
  /** Runs that have a place in a process. */
  running = 0;
  /** How many runs have ever started. */
  starts = 0;
  /** See `isDue`. */
  kept: Kept<R, P> | undefined;
  /** `starts` when a run for which a process had been kept last started or was withdrawn. */
  keptUntil = 0;
  #last = 0;

  /** From now on this process takes runs. */
  opens(process: P): void {
    const open = this.open.get(process.domain);
    if (open === undefined) this.open.set(process.domain, [process]);
    else open.push(process);
  }

  /** It takes no more. Nothing changes if it took none. */
  closes(process: P): void {
    const { domain } = process;
    const open = this.open.get(domain);
    const at = open === undefined ? -1 : open.indexOf(process);
    if (at < 0) return;
    if (open!.length === 1) this.open.delete(domain);
    else open!.splice(at, 1);
    if (this.kept?.process === process) this.kept = { tenant: this.kept.tenant, process: undefined };
  }

  /** It is new, or its process has handed it back. Its place among those of its tenant is that of its `order`. */
  wait(run: R): Tenant<R> {
    const name = run.request.tenant;
    let tenant = this.tenants.get(name);
    if (tenant === undefined) this.tenants.set(name, (tenant = new Member(name)));
    if (tenant.next === undefined) {
      this.#toTheBack(tenant);
      if (tenant.running === 0) tenant.since = this.starts;
    }
    tenant.waiting.set(run, run.order);
    if (tenant.next === run) this.#look(tenant);
    return tenant;
  }

  /** It waits no more, and has not started. */
  withdraw(run: R): void {
    const tenant = this.tenants.get(run.request.tenant)!;
    // It had its turn, as if it had started. Or a tenant that cancels could have a process kept for each of its runs, and the
    // next tenant would wait for ever.
    const hadTurn = tenant.next === run && this.#hadTurn(tenant);
    tenant.waiting.delete(run);
    if (tenant.next === undefined) this.line.delete(tenant);
    else if (hadTurn) this.#toTheBack(tenant);
    this.#look(tenant);
    this.#forget(tenant);
  }

  /** It waited, and has a place in a process now. */
  started(run: R): void {
    const tenant = this.tenants.get(run.request.tenant)!;
    tenant.waiting.delete(run);
    tenant.running++;
    this.running++;
    this.starts++;
    this.#hadTurn(tenant);
    if (tenant.next === undefined) this.line.delete(tenant);
    else this.#toTheBack(tenant);
    this.#look(tenant);
  }

  /**
   * It has given up its place. If its program did not stop, or its memory is still being given back, its thread `stays`: it takes a
   * processor and holds memory, so it counts for its tenant until `back`. Not for the others, or one tenant could take all of
   * `maxRuns`.
   */
  left(run: R, stays = false): void {
    const { tenant } = run.request;
    this.running--;
    if (!stays) this.back(tenant);
  }

  /** A run of this tenant is gone, with its thread. */
  back(name: string): void {
    const tenant = this.tenants.get(name)!;
    tenant.running--;
    if (tenant.running === 0) tenant.since = this.starts;
    this.#forget(tenant);
  }

  /** Whether a process was kept for it. From now on none is. */
  #hadTurn(tenant: Member<R>): boolean {
    if (this.kept?.tenant !== tenant) return false;
    this.kept = undefined;
    this.keptUntil = this.starts;
    return true;
  }

  #toTheBack(tenant: Member<R>): void {
    tenant.turn = ++this.#last;
    this.line.set(tenant, tenant.turn);
  }

  /** Its next run or its turn is another one. */
  #look(tenant: Member<R>): void {
    if (tenant.next !== undefined && isSentAway(tenant.next)) this.sentAway.set(tenant, tenant.turn);
    else this.sentAway.delete(tenant);
  }

  #forget(tenant: Member<R>): void {
    if (tenant.running === 0 && tenant.next === undefined) this.tenants.delete(tenant.name);
  }
}

/** Who waits, as `Turns` has it. */
export interface Waiting<R, P> {
  /** In the order of their turns. */
  readonly line: Iterable<Tenant<R>> & { readonly size: number };
  readonly sentAway: Iterable<Tenant<R>>;
  readonly tenants: { get(name: string): Tenant<R> | undefined };
  readonly open: { get(domain: string): readonly P[] | undefined };
  readonly marked: { readonly size: number; has(tenant: number): boolean };
  readonly separated: { readonly size: number; has(tenant: number): boolean };
  readonly running: number;
  readonly starts: number;
  readonly kept: Kept<R, P> | undefined;
  readonly keptUntil: number;
}

/** Whose the processes of all tenants are. */
const ALL = "";

/** The name of those that share processes with this tenant. */
export function domainOf(tenant: string, { shared }: Rules): string {
  return shared ? ALL : tenant;
}

/** How many processes that were up have handed it back. */
export function handedBack({ handed, neverUp }: Work): number {
  return handed - neverUp;
}

/** Whether a process had no room for it, or so many have handed it back: it gets one of its own rather than wait for others. */
function isSentAway(run: Work): boolean {
  return run.foundNoRoom || handedBack(run) >= MOST_HANDED_BACK;
}

/**
 * Whether that is so often that it gets one of its own. If a tenant has its own processes, there is no other to ask than
 * the one that had no room. That may be so for as long as a program goes on, so once is enough then.
 */
function needsOwn(run: Work, { shared }: Rules): boolean {
  return handedBack(run) >= MOST_HANDED_BACK || (run.foundNoRoom && !shared);
}

/**
 * Whether a process is to be kept for the next run of this tenant, which has room in none. Runs that have go past it, or
 * one tenant could hold back all others with a large one. For the same reason it does not wait for ever: if none of its
 * tenant is at work, and since then `maxRuns` others have started, one process takes no new runs until it has room there.
 * That goes for one tenant at a time, and `maxRuns` others start before it is the turn of the next. If the process takes no
 * more runs before that, the tenant gets another one kept.
 */
function isDue<R, P>({ maxRuns }: Rules, { starts, kept, keptUntil }: Waiting<R, P>, tenant: Tenant<R>): boolean {
  if (kept !== undefined) return kept.tenant === tenant && kept.process === undefined;
  return tenant.running === 0 && starts - Math.max(tenant.since, keptUntil) >= maxRuns;
}

/**
 * The first tenant in line whose next run can start. All is decided anew at each step, so one further back gets only
 * what those ahead of it leave.
 *
 * - One that needs a process gets the place of an idle one. If none is idle, it is promised a busy one, which gets
 *   no new runs until it is idle. Otherwise tenants that always have a next run would keep theirs for ever.
 * - A process that is leaving takes nobody's place, see `mostProcesses`. That goes for the one of a run that gets its own
 *   as well. So one that was sent away waits behind nobody: if those ahead of it have all that there is, it goes past them.
 * - In processes of all a run goes to the oldest that has room, so later ones become idle and end. If none has, it gets one
 *   more. If there may be no more, it asks in the oldest that `isFull` and has room as far as is known here. If there is
 *   none either, it waits until one has room, and those behind it go on: but see `isDue`. One that was sent away for want of
 *   room does neither, and gets one of its own. So a program that has more than it counts with costs each run of others
 *   two vain ways at most, and keeps none waiting.
 *
 * Or a process is to be kept from now on, and then all is to be decided again.
 *
 * However many tenants wait, it looks only at those that have a run at work or a process, at one more for each
 * process, at one beyond, and at `MOST_WITHOUT_ROOM`. While a process is kept, also at all ahead of the one it is kept for.
 * Then only at those whose next run was sent away, up to the first that is below its maximum.
 */
export function nextStep<R extends Work, P extends Place>(
  rules: Rules,
  waiting: Waiting<R, P>,
  processes: Iterable<P> & { readonly size: number },
): Step<R, P> | { readonly keep: Kept<R, P> } | undefined {
  if (waiting.running >= rules.maxRuns) return undefined;
  const promised = new Set<P>();
  let room: Room<P> | undefined;
  // In processes of all: no run that takes as much as this has room in any, and so many were found to have none.
  let tooMuch = Infinity;
  let withoutRoom = 0;
  const { mostWithoutRoom = MOST_WITHOUT_ROOM } = rules;
  const mostHeapMiB = mostHeapOf(rules);
  for (const tenant of waiting.line) {
    if (tenant.running >= rules.maxRunsPerTenant) continue;
    const next = tenant.next!;
    let isAlone =
      needsOwn(next, rules) ||
      (waiting.marked.size > 0 && waiting.marked.has(tenant.number)) ||
      (waiting.separated.size > 0 && waiting.separated.has(tenant.number));
    // Nothing to add up with the default options, or if none of its runs is at work.
    if (rules.shared && !isAlone && mostHeapMiB < Infinity && tenant.running > 0) {
      const has = heapIn(waiting, tenant);
      if (has > 0 && has + heapOf(next) > mostHeapMiB) {
        if (!next.foundNoRoom) continue;
        // In a process of its own it keeps no room from anybody.
        isAlone = true;
      }
    }
    const isAmongAll = rules.shared && !isAlone;
    let full: P | undefined;
    if (isAmongAll) {
      const heapMiB = heapOf(next);
      const process = heapMiB < tooMuch || waiting.kept?.tenant === tenant ? withRoom(waiting, tenant, heapMiB, next.noRoomIn) : undefined;
      if (process === undefined) tooMuch = Math.min(tooMuch, heapMiB);
      else if (process.isFull || process.number === next.noRoomIn) full = process;
      else return { tenant, process, isAlone, instead: undefined };
    } else if (!isAlone) {
      const process = waiting.open.get(tenant.name)?.[0];
      if (process !== undefined) {
        if (!promised.has(process) && hasRoom(process, heapOf(next))) return { tenant, process, isAlone, instead: undefined };
        continue;
      }
    }
    const step = { tenant, process: undefined, isAlone };
    if (processes.size < rules.maxProcesses) return { ...step, instead: undefined };
    room ??= roomOf(rules, waiting, processes);
    if (isAlone ? room.mayGrow : room.hasPlace) return { ...step, instead: undefined };
    if (room.ending !== undefined && (isAlone || room.mayTake)) return { ...step, instead: room.ending };
    if (isAmongAll) {
      if (next.foundNoRoom) {
        // At the bound two are idle at least, see `mostProcesses`. Here that is the one that had no room for it, and one that is kept
        // for another tenant. One of them goes for it, or this run and all behind it would wait beside both.
        if (!room.mayGrow && room.ending === undefined && room.idle !== undefined) {
          return { tenant, process: undefined, isAlone: true, instead: room.idle };
        }
        break;
      }
      if (full !== undefined) return { ...step, process: full, instead: undefined };
      if (isDue(rules, waiting, tenant)) return { keep: { tenant, process: firstWithRoom(waiting, heapOf(next)) } };
      // Not before the one that a process is kept for: nobody else gets that, so all could wait for ever. Nobody comes to be
      // ahead of it, so there are few more: those that had a run at work when it was their turn to be looked at.
      if (++withoutRoom >= mostWithoutRoom && !(waiting.kept !== undefined && waiting.kept.tenant.turn > tenant.turn)) break;
      continue;
    }
    // If even the last owner in line is ahead, all idle processes stay for their owners, also on every later turn.
    if (room.idle !== undefined && room.idleTurn >= tenant.turn) return { ...step, instead: room.idle };
    let other = room.busy?.next().value;
    // A process stays for its own tenant if that is ahead.
    while (other !== undefined && other.turn < tenant.turn) other = room.busy?.next().value;
    // Then every process is promised or stays for one ahead, and nobody behind can start but in one of its own.
    if (other === undefined) break;
    promised.add(other.process);
  }
  // If there is no more room at all, one is idle, see `mostProcesses`. Its own tenant is ahead then and waits only until its
  // forms are made there, which does not take long.
  if (room !== undefined && (room.mayGrow || room.ending !== undefined)) {
    for (const tenant of waiting.sentAway) {
      if (tenant.running >= rules.maxRunsPerTenant) continue;
      return { tenant, process: undefined, isAlone: true, instead: room.mayGrow ? undefined : room.ending };
    }
  }
  return besideFirst(rules, waiting, promised);
}

/** What the runs of this tenant take in the processes of all that take runs. */
function heapIn<R, P extends Place>({ open }: Waiting<R, P>, { name }: Tenant<R>): number {
  let heapMiB = 0;
  for (const { runs } of open.get(ALL) ?? []) for (const run of runs) if (run.request.tenant === name) heapMiB += heapOf(run);
  return heapMiB;
}

/** The oldest process of all that has room for the next run of this tenant, mostly the first. One that `isFull`, or had no room for that run, only if no other has. */
function withRoom<R, P extends Place>({ open, kept }: Waiting<R, P>, tenant: Tenant<R>, heapMiB: number, noRoomIn: number | undefined): P | undefined {
  let full: P | undefined;
  for (const process of open.get(ALL) ?? []) {
    if (!hasRoom(process, heapMiB) || (kept?.process === process && kept.tenant !== tenant)) continue;
    if (!process.isFull && process.number !== noRoomIn) return process;
    full ??= process;
  }
  return full;
}

/** The process of all that has so much room first, as far as anybody knows. There is one: an empty one has room for any run. */
function firstWithRoom<P extends Place>({ open }: { readonly open: Waiting<unknown, P>["open"] }, heapMiB: number): P {
  let first: { readonly process: P; readonly at: number } | undefined;
  for (const process of open.get(ALL)!) {
    let has = process.heapMiB;
    let at = 0;
    for (const run of [...process.runs].sort((a, b) => overBy(a) - overBy(b))) {
      if (has + heapMiB <= HEAP_MIB) break;
      has -= heapOf(run);
      // Nobody knows yet when those end that begin when it is ready.
      at = process.isReady ? overBy(run) : Infinity;
    }
    if (first === undefined || at < first.at) first = { process, at };
  }
  return first!.process;
}

/**
 * A promised process still takes runs of its tenant until it is ready for the first one, or those that wait when the tenant
 * gets one that is or come in that turn of the event loop, if nobody else can use the place. They run side by side, so the
 * one it is promised to waits for one of them at most. Otherwise a service with more tenants than processes would start a
 * process for each run. As many as may run at once, also if some of them are cancelled: it may take long to be ready.
 *
 * One that is to have a process of its own does not go there. It waits until there may be one more: see where `sentAway` is
 * looked at.
 */
function besideFirst<R extends Work, P extends Place>(
  rules: Rules,
  { tenants }: Waiting<R, P>,
  promised: Iterable<P>,
): Step<R, P> | undefined {
  let first: Step<R, P> | undefined;
  for (const process of promised) {
    if (!isStarting(process) || process.taken >= rules.maxRunsPerTenant) continue;
    const tenant = tenants.get(process.domain);
    if (tenant?.next === undefined || tenant.running >= rules.maxRunsPerTenant) continue;
    if (needsOwn(tenant.next, rules) || !hasRoom(process, heapOf(tenant.next))) continue;
    if (first === undefined || tenant.turn < first.tenant.turn) first = { tenant, process, isAlone: false, instead: undefined };
  }
  return first;
}

function hasRoom(process: Place, heapMiB: number): boolean {
  return process.heapMiB + heapMiB <= HEAP_MIB;
}

/** Whether it has runs that begin when it is ready, or have begun only now. Nobody knows yet when they end. */
function isStarting({ isReady, isJustGiven, isLeaving, runs }: Place): boolean {
  if ((isReady && !isJustGiven) || isLeaving) return false;
  for (const { stoppedAt } of runs) if (stoppedAt === Infinity) return true;
  return false;
}

interface Room<P> {
  /** Whether there may be one more that takes runs, with nobody's place. */
  readonly hasPlace: boolean;
  /** Whether there may be one more that takes runs, in the place of one that ends. */
  readonly mayTake: boolean;
  /** Whether there may be one more of any kind. */
  readonly mayGrow: boolean;
  /** One that is about to be gone, and whose place nobody has yet. */
  readonly ending: P | undefined;
  /** The idle process to give up first, and its owner's turn. Infinity if nobody waits for it. */
  readonly idle: P | undefined;
  readonly idleTurn: number;
  /** In the order in which to promise them. */
  readonly busy: ArrayIterator<Busy<P>> | undefined;
}

interface Busy<P> {
  readonly process: P;
  /** Of its tenant. Behind all if that has no run waiting for this process. */
  readonly turn: number;
  readonly isReady: boolean;
  readonly busyUntil: number;
}

/**
 * The first to give up are the idle ones, then comes the one that is idle first; those that are not ready come last. Of
 * the idle ones that whose tenant is last in line or not there, then the longest idle.
 *
 * One that ends has its place until it is gone, unless it was for one run alone: that had none. So more than
 * `maxProcesses` come about only while some are leaving that still have runs, or while one ends that was driven out by a
 * tenant that got the spare one, and are left for no longer than it takes the system to end a process.
 */
function roomOf<R extends Work, P extends Place>(
  rules: Rules,
  { tenants }: Waiting<R, P>,
  processes: Iterable<P>,
): Room<P> {
  let idle: P | undefined;
  let idleTurn = 0;
  let busy: Busy<P>[] | undefined;
  let taking = 0;
  let ending: P | undefined;
  let all = 0;
  let endings = 0;
  for (const process of processes) {
    // Another one has its place already, or it has none.
    if (process.successor !== undefined || process.isBeside) continue;
    all++;
    if (process.isEnding) {
      // One that `maxProcesses` counts first: only that one makes room there.
      if (ending === undefined || (ending.isForOne && !process.isForOne)) ending = process;
      if (!process.isForOne) endings++;
      continue;
    }
    if (process.isLeaving) continue;
    taking++;
    const owner = tenants.get(process.domain);
    const next = owner?.next;
    const turn = owner !== undefined && next !== undefined && !needsOwn(next, rules) ? owner.turn : Infinity;
    if (!process.idle) {
      // Before it is ready it does not even give back a run that was cancelled.
      (busy ??= []).push({ process, turn, isReady: process.isReady, busyUntil: busyUntil(process) });
      continue;
    }
    // At its maximum with runs elsewhere, the tenant cannot use this process. If it is making a form here, it can soon.
    const elsewhere = owner !== undefined && owner.running >= rules.maxRunsPerTenant && !process.makesForms;
    const at = elsewhere ? Infinity : turn;
    // Keep the first on a full tie, as for busy processes.
    if (idle === undefined || at > idleTurn || (at === idleTurn && process.idleSince < idle.idleSince)) {
      idle = process;
      idleTurn = at;
    }
  }
  const { maxProcesses } = rules;
  const mayGrow = all < mostProcesses(rules);
  const hasPlace = mayGrow && taking + endings < maxProcesses;
  if (!hasPlace) busy?.sort(byRoom);
  return { hasPlace, mayTake: taking < maxProcesses, mayGrow, ending, idle, idleTurn, busy: busy?.values() };
}

function byRoom<P>(a: Busy<P>, b: Busy<P>): number {
  return Number(b.isReady) - Number(a.isReady) || a.busyUntil - b.busyUntil;
}

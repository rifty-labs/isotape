import { Line } from "./line.ts";
import { numberOf } from "./tenant-number.ts";

/** What all heaps of one process may take together; docs/protocol.md, "Heap". */
const HEAP_MIB = 3584;
/** What V8 may take of it for one run beyond `heapMiB`. */
const HEAP_MARGIN_MIB = 48;
/**
 * So many processes in a row may hand a run back, because a program of another run made them take no more. After that it
 * gets one that takes no other run, where nothing can come before it.
 */
export const MOST_HANDED_BACK = 2;

/** What counts of a run here. */
export interface Work {
  /** Lower came earlier. */
  readonly order: number;
  readonly request: {
    readonly tenant: string;
    readonly limits: { readonly heapMiB: number; readonly wallMs: number };
  };
  readonly startedAt: number;
  /** When it was cancelled or settled. Its process ends it soon after that. */
  readonly stoppedAt: number;
  /** How many processes it was given to. While it waits, each of them has given it back. */
  readonly handed: number;
  /** How many of them were spare ones that never were up. No program had anything to do with that. */
  readonly neverUp: number;
}

/** What counts of a process here. */
export interface Place {
  /** Whose runs it takes. */
  readonly domain: string;
  /** Those that have a place in it. */
  readonly runs: Iterable<Work>;
  /** What they take of its heap, as `heapOf` has it. */
  readonly heapMiB: number;
  /** How many it was ever given. */
  readonly taken: number;
  readonly idle: boolean;
  readonly idleSince: number;
  /** Whether the system has started it, and it has said that it can run programs. */
  readonly isReady: boolean;
  /**
   * Whether it takes no more runs: a program in it did not stop, programs have left too much in it, or it was started for
   * one run alone. Those it has go on.
   */
  readonly isLeaving: boolean;
  /** Whether it was started for one run alone. It never has a place in `maxProcesses`. */
  readonly isForOne: boolean;
  /** Whether it is about to be gone. */
  readonly isEnding: boolean;
  /** The one that is started when this one is gone. */
  readonly successor: object | undefined;
}

export interface Tenant<R> {
  readonly name: string;
  /** Lower is further ahead. */
  readonly turn: number;
  /** Its runs that have a place in a process, and its programs that have ended and whose threads go on. */
  readonly running: number;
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
  /** Whether all tenants have one process. */
  readonly shared: boolean;
}

/** A tenant whose next run starts. */
export interface Step<R, P> {
  readonly tenant: Tenant<R>;
  /** Whether it gets a process that takes no other run. */
  readonly isAlone: boolean;
  /** The process that ends for the new one if there may be no more. That takes its place. */
  readonly instead: P | undefined;
}

/**
 * How many processes there may be with those that take no more runs. Each of these has a run, or is ended at once. So when
 * a run may start, fewer than `maxRuns` are busy, and at this bound one is idle or about to be gone: nobody ever waits
 * for the runs in a process that is leaving, however long they go on and however often a tenant brings that about.
 */
export function mostProcesses({ maxRuns, maxProcesses }: Rules): number {
  return Math.max(maxProcesses, maxRuns + 1);
}

/** What a run takes of the heap of its process. */
export function heapOf({ request }: Work): number {
  return request.limits.heapMiB + HEAP_MARGIN_MIB;
}

/**
 * When it is idle, but for a few seconds: each of its runs has reached its wall limit then, was cancelled or has ended.
 * Later if a run had to wait in the worker for others: this only compares processes.
 */
export function busyUntil({ runs }: Place): number {
  let until = 0;
  for (const { startedAt, stoppedAt, request } of runs) {
    until = Math.max(until, Math.min(startedAt + request.limits.wallMs, stoppedAt));
  }
  return until;
}

class Member<R extends Work> implements Tenant<R> {
  readonly name: string;
  readonly waiting = new Line<R>();
  turn = 0;
  running = 0;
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
 * run begins to wait, and goes to the back again when one of its runs starts, whatever becomes of that. Nothing else
 * moves it: neither a run that is cancelled while it waits, nor one that cannot be sent.
 */
export class Turns<R extends Work, P> {
  /** Also those at their maximum. */
  readonly line = new Line<Member<R>>();
  /** Those with a run, waiting or not. */
  readonly tenants = new Map<string, Member<R>>();
  /** The processes that take runs, by whose. */
  readonly open = new Map<string, P>();
  /**
   * The numbers of those whose programs have worn out a process of all tenants that is still there. Meanwhile none of their
   * runs goes to any process of all, and each gets one that takes no other. So a tenant can have worn out only those that
   * were open to it before. One at a time is open, so that is one. That goes by what programs have left and not by who
   * meant to, so it must cost no more than time: for each run the start of a process, and compiling anew.
   */
  marked: ReadonlySet<number> = new Set();
  /** Runs that have a place in a process. */
  running = 0;
  #last = 0;

  /** It is new, or its process has handed it back. Its place among those of its tenant is that of its `order`. */
  wait(run: R): void {
    const name = run.request.tenant;
    let tenant = this.tenants.get(name);
    if (tenant === undefined) this.tenants.set(name, (tenant = new Member(name)));
    if (tenant.next === undefined) this.#toTheBack(tenant);
    tenant.waiting.set(run, run.order);
  }

  /** It waits no more, and has not started. */
  withdraw(run: R): void {
    const tenant = this.tenants.get(run.request.tenant)!;
    tenant.waiting.delete(run);
    if (tenant.next === undefined) this.line.delete(tenant);
    this.#forget(tenant);
  }

  /** It waited, and has a place in a process now. */
  started(run: R): void {
    const tenant = this.tenants.get(run.request.tenant)!;
    tenant.waiting.delete(run);
    tenant.running++;
    this.running++;
    if (tenant.next === undefined) this.line.delete(tenant);
    else this.#toTheBack(tenant);
  }

  /**
   * It has given up its place. If its program did not stop, its thread `stays`: it takes a processor and holds its memory,
   * so it counts for its tenant until `back`. Not for the others, or one tenant could take all of `maxRuns`.
   */
  left(run: R, stays = false): void {
    this.running--;
    if (!stays) this.back(run.request.tenant);
  }

  /** A run of this tenant is gone, with its thread. */
  back(name: string): void {
    const tenant = this.tenants.get(name)!;
    tenant.running--;
    this.#forget(tenant);
  }

  #toTheBack(tenant: Member<R>): void {
    tenant.turn = ++this.#last;
    this.line.set(tenant, tenant.turn);
  }

  #forget(tenant: Member<R>): void {
    if (tenant.running === 0 && tenant.next === undefined) this.tenants.delete(tenant.name);
  }
}

/** Who waits, as `Turns` has it. */
export interface Waiting<R, P> {
  /** In the order of their turns. */
  readonly line: Iterable<Tenant<R>> & { readonly size: number };
  readonly tenants: { get(name: string): Tenant<R> | undefined };
  readonly open: { get(domain: string): P | undefined };
  readonly marked: { readonly size: number; has(tenant: number): boolean };
  readonly running: number;
}

/** The name of those that share a process with this tenant. */
export function domainOf(tenant: string, { shared }: Rules): string {
  return shared ? "" : tenant;
}

/** How many processes that were up have handed it back. */
export function handedBack({ handed, neverUp }: Work): number {
  return handed - neverUp;
}

/** Whether that is so often that it gets one of its own. */
function needsOwn(run: Work): boolean {
  return handedBack(run) >= MOST_HANDED_BACK;
}

/**
 * The first tenant in line whose next run can start. All is decided anew at each step, so one further back gets only
 * what those ahead of it leave:
 * - one that needs a process gets the place of an idle one. If none is idle, it is promised a busy one, which gets
 *   no new runs until it is idle. Otherwise tenants that always have a next run would keep theirs for ever;
 * - a process that is leaving takes nobody's place, see `mostProcesses`. That goes for the one of a run that gets its own
 *   as well, so such a run only waits for its turn;
 * - in a shared process, one that waits for heap holds back all behind it, or it might wait for ever.
 *
 * However many tenants wait, it looks only at those that have a run at work or a process, at one more for each
 * process, and at one beyond.
 */
export function nextStep<R extends Work, P extends Place>(
  rules: Rules,
  waiting: Waiting<R, P>,
  processes: Iterable<P> & { readonly size: number },
): Step<R, P> | undefined {
  if (waiting.running >= rules.maxRuns) return undefined;
  const promised = new Set<P>();
  let room: Room<P> | undefined;
  for (const tenant of waiting.line) {
    if (tenant.running >= rules.maxRunsPerTenant) continue;
    const isAlone = needsOwn(tenant.next!) || (waiting.marked.size > 0 && waiting.marked.has(tenant.number));
    const process = isAlone ? undefined : waiting.open.get(domainOf(tenant.name, rules));
    if (process !== undefined) {
      if (!promised.has(process) && fits(tenant, process)) return { tenant, isAlone, instead: undefined };
    } else {
      if (processes.size < rules.maxProcesses) return { tenant, isAlone, instead: undefined };
      room ??= roomOf(rules, waiting, processes);
      if (isAlone ? room.mayGrow : room.hasPlace) return { tenant, isAlone, instead: undefined };
      if (room.ending !== undefined && (isAlone || room.mayTake)) return { tenant, isAlone, instead: room.ending };
      let other = room.others.next().value;
      // A process stays for its own tenant if that is ahead.
      while (other !== undefined && other.turn < tenant.turn) other = room.others.next().value;
      // Then every process is promised or stays for one ahead, and nobody behind can start.
      if (other === undefined) break;
      if (other.isIdle) return { tenant, isAlone, instead: other.process };
      promised.add(other.process);
    }
    // All behind it wait too. Most need the same process. A run that gets its own does not, but it waits for its turn.
    if (rules.shared) return undefined;
  }
  return besideFirst(rules, waiting, promised);
}

/**
 * A promised process still takes runs of its tenant until it is ready for the first one, if nobody else can use the
 * place. They run side by side, so the one it is promised to waits for one of them at most. Otherwise a service with
 * more tenants than processes would start a process for each run. As many as may run at once, also if some of them are
 * cancelled: it may take long to be ready.
 */
function besideFirst<R extends Work, P extends Place>(
  rules: Rules,
  { tenants }: Waiting<R, P>,
  promised: Iterable<P>,
): Step<R, P> | undefined {
  let first: Tenant<R> | undefined;
  for (const process of promised) {
    if (!isStarting(process) || process.taken >= rules.maxRunsPerTenant) continue;
    const tenant = tenants.get(process.domain);
    if (tenant?.next === undefined || needsOwn(tenant.next) || tenant.running >= rules.maxRunsPerTenant) continue;
    if (!fits(tenant, process)) continue;
    if (first === undefined || tenant.turn < first.turn) first = tenant;
  }
  return first && { tenant: first, isAlone: false, instead: undefined };
}

function fits<R extends Work>({ next }: Tenant<R>, { heapMiB }: Place): boolean {
  return heapMiB + heapOf(next!) <= HEAP_MIB;
}

/** Whether it has runs that begin when it is ready. Nobody knows yet when they end. */
function isStarting({ isReady, isLeaving, runs }: Place): boolean {
  if (isReady || isLeaving) return false;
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
  /** Those that take runs. First the one to give up first. */
  readonly others: Iterator<Candidate<P>, undefined>;
}

interface Candidate<P> {
  readonly process: P;
  /** Of its tenant. Behind all if that has no run waiting for this process. */
  readonly turn: number;
  readonly isIdle: boolean;
  readonly isReady: boolean;
  readonly busyUntil: number;
}

/**
 * The first to give up are the idle ones, then comes the one that is idle first; those that are not ready come last. Of
 * the idle ones that whose tenant is last in line or not there, then the longest idle.
 *
 * One that ends has its place until it is gone, unless it was for one run alone: that had none. So more than
 * `maxProcesses` come about only while some are leaving that still have runs, and are left when those have ended for no
 * longer than it takes the system to end a process.
 */
function roomOf<R extends Work, P extends Place>(
  rules: Rules,
  { tenants }: Waiting<R, P>,
  processes: Iterable<P>,
): Room<P> {
  const others: Candidate<P>[] = [];
  let ending: P | undefined;
  let all = 0;
  let endings = 0;
  for (const process of processes) {
    // Another one has its place already.
    if (process.successor !== undefined) continue;
    all++;
    if (process.isEnding) {
      // One that `maxProcesses` counts first: only that one makes room there.
      if (ending === undefined || (ending.isForOne && !process.isForOne)) ending = process;
      if (!process.isForOne) endings++;
    } else if (!process.isLeaving) others.push(candidate(rules, process, tenants.get(process.domain)));
  }
  const { maxProcesses } = rules;
  const mayGrow = all < mostProcesses(rules);
  const hasPlace = mayGrow && others.length + endings < maxProcesses;
  if (!hasPlace) others.sort(byRoom);
  return { hasPlace, mayTake: others.length < maxProcesses, mayGrow, ending, others: others.values() as Iterator<Candidate<P>, undefined> };
}

function candidate<P extends Place>(rules: Rules, process: P, owner: Tenant<Work> | undefined): Candidate<P> {
  const { idle, isReady } = process;
  // It is idle and its tenant ahead only if that is at its maximum, with runs elsewhere or programs that did not stop. That
  // may take long.
  const isAwaited = owner?.next !== undefined && !needsOwn(owner.next) && !(idle && owner.running >= rules.maxRunsPerTenant);
  // Before it is ready it does not even give back a run that was cancelled.
  return { process, turn: isAwaited ? owner.turn : Infinity, isIdle: idle, isReady, busyUntil: busyUntil(process) };
}

function byRoom<P extends Place>(a: Candidate<P>, b: Candidate<P>): number {
  if (a.isIdle !== b.isIdle) return a.isIdle ? -1 : 1;
  if (!a.isIdle) return Number(b.isReady) - Number(a.isReady) || a.busyUntil - b.busyUntil;
  if (a.turn !== b.turn) return a.turn > b.turn ? -1 : 1;
  return a.process.idleSince - b.process.idleSince;
}

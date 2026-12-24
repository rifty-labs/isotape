import { Line } from "./line.ts";

/** What all heaps of one process may take together; docs/protocol.md, "Heap". */
const HEAP_MIB = 3584;
/** What V8 may take of it for one run beyond `heapMiB`. */
const HEAP_MARGIN_MIB = 48;
/** A worker ends a program that ignores its limit itself, after one second. This is for one that does not. */
export const LATE_MS = 10_000;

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
  /** Whether it takes no more runs. */
  readonly isLeaving: boolean;
  /**
   * Since when it has only seconds left for the runs it has: a program did not stop, or it is worn out and has to make
   * room. Else `Infinity`: the runs of a worn-out process have all their time.
   */
  readonly leavingSince: number;
  /** Whether it is leaving only because programs have left too much in it. */
  readonly isWornOut: boolean;
  /** Whether it is about to be gone. */
  readonly isEnding: boolean;
  /** The one that is started when this one is gone. */
  readonly successor: object | undefined;
}

export interface Tenant<R> {
  readonly name: string;
  /** Lower is further ahead. */
  readonly turn: number;
  /** Its runs that have a place in a process. */
  readonly running: number;
  /** The first of its runs that wait. */
  readonly next: R | undefined;
}

export interface Rules {
  readonly maxRuns: number;
  readonly maxRunsPerTenant: number;
  readonly maxProcesses: number;
  /** Whether all tenants have one process. */
  readonly shared: boolean;
}

/** A tenant whose next run starts, and the process that ends for it if there may be no more: the new one takes its place. */
export interface Step<R, P> {
  readonly tenant: Tenant<R>;
  readonly instead: P | undefined;
}

/** Whether a run that may start has a place whatever the others do: each busy process has a run, so one is idle. */
function hasAlwaysPlace({ maxRuns, maxProcesses }: Rules): boolean {
  return maxProcesses > maxRuns;
}

/** What a run takes of the heap of its process. */
export function heapOf({ request }: Work): number {
  return request.limits.heapMiB + HEAP_MARGIN_MIB;
}

/**
 * When it is idle, but for a few seconds: each of its runs has reached its wall limit then, or was cancelled or
 * has ended already, or the process is ended.
 */
export function busyUntil({ runs, leavingSince }: Place): number {
  let until = 0;
  for (const { startedAt, stoppedAt, request } of runs) {
    until = Math.max(until, Math.min(startedAt + request.limits.wallMs, stoppedAt));
  }
  return Math.min(until, leavingSince + LATE_MS);
}

class Member<R extends Work> implements Tenant<R> {
  readonly name: string;
  readonly waiting = new Line<R>();
  turn = 0;
  running = 0;

  constructor(name: string) {
    this.name = name;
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

  /** It has given up its place. */
  left(run: R): void {
    const tenant = this.tenants.get(run.request.tenant)!;
    tenant.running--;
    this.running--;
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
  readonly running: number;
}

/** The name of those that share a process with this tenant. */
export function domainOf(tenant: string, { shared }: Rules): string {
  return shared ? "" : tenant;
}

/**
 * The first tenant in line whose next run can start. All is decided anew at each step, so one further back gets only
 * what those ahead of it leave:
 * - one that needs a process gets the place of an idle one. If none is idle, it is promised a busy one, which gets
 *   no new runs until it is idle. Otherwise tenants that always have a next run would keep theirs for ever;
 * - but not one that still has runs in a process that is leaving: if there may be no more processes, it waits for the
 *   end of that, or a tenant with programs that do not stop would take the places of all others, one after another.
 *   A worn-out process may go on for as long as its runs may, so where there is always a place nobody waits for that;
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
    const domain = domainOf(tenant.name, rules);
    const process = waiting.open.get(domain);
    if (process !== undefined) {
      if (!promised.has(process) && fits(tenant, process)) return { tenant, instead: undefined };
    } else {
      if (processes.size < rules.maxProcesses) return { tenant, instead: undefined };
      room ??= roomOf(rules, waiting, processes);
      if (!room.isFull) return { tenant, instead: undefined };
      if (!room.leaving.has(domain)) {
        let other = room.others.next().value;
        // A process stays for its own tenant if that is ahead. One is enough: more than one may be leaving.
        while (other !== undefined && other.turn < tenant.turn && !room.kept.has(other.process.domain)) {
          room.kept.add(other.process.domain);
          other = room.others.next().value;
        }
        // Then every process is promised or stays for one ahead, and nobody behind can start.
        if (other === undefined) break;
        if (other.isFree) return { tenant, instead: other.process };
        promised.add(other.process);
      }
    }
    // All behind it need the same process.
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
    if (tenant?.next === undefined || tenant.running >= rules.maxRunsPerTenant || !fits(tenant, process)) continue;
    if (first === undefined || tenant.turn < first.turn) first = tenant;
  }
  return first && { tenant: first, instead: undefined };
}

/**
 * The worn-out processes that have to make room now: all places are taken, and runs of other tenants wait for one.
 * From then on they have seconds left, not all the time of their runs. Without this a tenant could wear out one process
 * after another, keep a long run in each, and so hold every place for as long as its limits allow.
 *
 * That is never taken back, whoever comes, ends or is cancelled later: else something that happens again and again could
 * put it off for ever. So each tenant that waits for a place has one that comes free, from the start, and not one after
 * the other: one that comes free anyway, or that of a worn-out process. In a shared process one place is for all.
 *
 * Nobody's own runs are ended for its next one, which waits for them. But if a place its own next run would get is
 * needed for one behind it, both need one.
 *
 * To be asked again until there is none: a tenant may need another place now that its own one goes to one ahead of it.
 */
export function toMakeRoom<R extends Work, P extends Place>(
  rules: Rules,
  { line, tenants, open }: Waiting<R, P>,
  processes: Iterable<P> & { readonly size: number },
): P[] {
  if (hasAlwaysPlace(rules) || line.size === 0 || processes.size < rules.maxProcesses) return [];
  if (rules.shared && open.get("") !== undefined) return [];
  let places = 0;
  /** Those that come free, and are for nobody yet. */
  let free = 0;
  /** Who has a run in one of them. */
  const going = new Set<string>();
  const worn: P[] = [];
  for (const process of processes) {
    if (process.successor !== undefined) continue;
    places++;
    if (process.idle || process.isEnding) free++;
    else if (process.leavingSince < Infinity) {
      free++;
      going.add(process.domain);
    } else if (process.isWornOut) worn.push(process);
  }
  if (worn.length === 0 || places < rules.maxProcesses) return [];
  const mayStart = ({ next, running }: Tenant<R>) => next !== undefined && running < rules.maxRunsPerTenant;
  if (rules.shared) {
    if (free > 0) return [];
    for (const tenant of line) {
      if (!mayStart(tenant)) continue;
      const one = firstIdle(worn.filter(({ runs }) => hasOthers(runs, tenant.name)))[0];
      if (one !== undefined) return [one];
    }
    return [];
  }
  // First those whose place is not for the next run of their own tenant.
  const isForOwn = ({ domain }: P) => {
    const owner = tenants.get(domain);
    return owner !== undefined && mayStart(owner) && open.get(domain) === undefined;
  };
  const others = [...firstIdle(worn.filter((one) => !isForOwn(one))), ...firstIdle(worn.filter(isForOwn))].values();
  const staying = new Set(worn.map(({ domain }) => domain));
  /** Who waits for one of these, and is ahead of the one looked at. */
  const ahead = new Set<string>();
  const needed: P[] = [];
  for (const tenant of line) {
    if (!mayStart(tenant)) continue;
    const { name } = tenant;
    const process = open.get(name);
    if (process !== undefined) {
      // It waits for a run to end, and has its place.
      if (process.idle && free > 0) free--;
    } else if (free > 0 && (going.has(name) || !staying.has(name))) free--;
    else if (staying.has(name)) ahead.add(name);
    else {
      let one: P | undefined;
      do {
        one = others.next().value;
        if (one === undefined) return needed;
        needed.push(one);
        // If this place goes to its own tenant, ahead of this one, it takes one more.
      } while (ahead.delete(one.domain));
    }
  }
  return needed;
}

function firstIdle<P extends Place>(processes: readonly P[]): P[] {
  const all = processes.map((process) => ({ process, until: busyUntil(process) }));
  return all.sort((a, b) => a.until - b.until).map(({ process }) => process);
}

function hasOthers(runs: Iterable<Work>, tenant: string): boolean {
  for (const { request } of runs) if (request.tenant !== tenant) return true;
  return false;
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
  /** Whether there may be no more processes. */
  readonly isFull: boolean;
  /** Whose runs are still at work in a process that takes no more. */
  readonly leaving: ReadonlySet<string>;
  /** Whose next run has a process, or the place of one, kept for it. */
  readonly kept: Set<string>;
  /** First the one to give up first. */
  readonly others: Iterator<Candidate<P>, undefined>;
}

interface Candidate<P> {
  readonly process: P;
  /** Of its tenant. Behind all if that has no run waiting for this process, or for its place if it is leaving. */
  readonly turn: number;
  /** Whether nothing runs in it that could go on. */
  readonly isFree: boolean;
  readonly isReady: boolean;
  readonly busyUntil: number;
}

/**
 * The one to give up first is one that ends anyway, then come the idle ones, then the one that is idle first; those
 * that are not ready come last. Of the idle ones that whose tenant is last in line or not there, then the longest idle.
 */
function roomOf<R extends Work, P extends Place>(
  rules: Rules,
  { tenants, open }: Waiting<R, P>,
  processes: Iterable<P>,
): Room<P> {
  const leaving = new Set<string>();
  const others: Candidate<P>[] = [];
  for (const process of processes) {
    // Another one has its place already.
    if (process.successor !== undefined) continue;
    const { domain, idle, isLeaving, isEnding } = process;
    if (isLeaving && !isEnding && !(process.isWornOut && hasAlwaysPlace(rules))) leaving.add(domain);
    const owner = rules.shared || (open.get(domain) ?? process) !== process ? undefined : tenants.get(domain);
    others.push({
      process,
      turn: owner?.next === undefined ? Infinity : owner.turn,
      isFree: isEnding || idle,
      // Until then it does not even give back a run that was cancelled. One that is leaving has its time.
      isReady: process.isReady || isLeaving,
      busyUntil: busyUntil(process),
    });
  }
  const isFull = others.length >= rules.maxProcesses;
  if (isFull) others.sort(byRoom);
  return { isFull, leaving, kept: new Set(), others: others.values() as Iterator<Candidate<P>, undefined> };
}

function byRoom<P extends Place>(a: Candidate<P>, b: Candidate<P>): number {
  if (a.isFree !== b.isFree) return a.isFree ? -1 : 1;
  if (!a.isFree) return Number(b.isReady) - Number(a.isReady) || a.busyUntil - b.busyUntil;
  if (a.process.isEnding !== b.process.isEnding) return a.process.isEnding ? -1 : 1;
  if (a.turn !== b.turn) return a.turn > b.turn ? -1 : 1;
  return a.process.idleSince - b.process.idleSince;
}

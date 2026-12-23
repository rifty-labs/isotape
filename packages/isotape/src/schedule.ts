/** The next run of those that go to one process: of one tenant, or of all if they share one. */
export interface Waiting<P> {
  /** Of those that go to one process. */
  readonly name: string;
  /** Lower came earlier. */
  readonly order: number;
  /** The process that takes it. None if it needs a new one. */
  readonly process: P | undefined;
  /** Whether that process has heap left for it. */
  readonly fits: boolean;
}

export interface Place {
  /** The name of those whose runs it takes. */
  readonly domain: string;
  readonly idle: boolean;
  readonly idleSince: number;
  /** When it is idle at the latest, but for a few seconds. */
  readonly busyUntil: number;
  /** Whether it takes no more runs. It may go on for seconds with those it has. */
  readonly isLeaving: boolean;
  /** Whether it is about to be gone. */
  readonly isEnding: boolean;
}

export interface State<W, P> {
  /** In their order. */
  readonly waiting: Iterable<W>;
  /** Without those that another one already takes the place of. */
  readonly processes: Iterable<P>;
  /** How many more runs may run. */
  readonly places: number;
  /** Whether there may be no more processes. */
  readonly full: boolean;
  /** The earliest run that waits to go to this process, also if its tenant is at its maximum. */
  waitingFor(process: P): { readonly order: number } | undefined;
}

/** A run to start, and the process that ends for it if there may be no more: the new one takes its place. */
export interface Step<W, P> {
  readonly run: W;
  readonly instead: P | undefined;
}

/**
 * The first waiting run that can start. Goes through them in their order, and all is decided anew at each step,
 * so a later run gets only what those before it leave:
 * - one that needs a process gets the place of an idle one. If none is idle, it is promised a busy one, which gets
 *   no new runs until it is idle. Otherwise tenants that always have a next run would keep theirs for ever;
 * - but not one whose tenant still has runs in a process that is leaving: it waits for the end of that, or a tenant
 *   with programs that do not stop would take the places of all others, one after another;
 * - one that waits for heap holds back the later ones of its process, or it might wait for ever.
 */
export function nextStep<P extends Place, W extends Waiting<P>>(state: State<W, P>): Step<W, P> | undefined {
  if (state.places <= 0) return undefined;
  const promised = new Set<P>();
  let room: Room<P> | undefined;
  for (const run of state.waiting) {
    const { process } = run;
    if (process === undefined ? !state.full : run.fits && !promised.has(process)) return { run, instead: undefined };
    if (process !== undefined) continue;
    room ??= roomOf(state);
    if (room.leaving.has(run.name)) continue;
    let other = room.others.next().value;
    // A process stays for a run of its own that came before this one.
    while (other !== undefined && other.order < run.order) other = room.others.next().value;
    // Then every process is promised or stays for an earlier run, and no later run can start.
    if (other === undefined) return undefined;
    if (other.isFree) return { run, instead: other.process };
    promised.add(other.process);
  }
  return undefined;
}

interface Room<P> {
  /** Whose runs are still at work in a process that takes no more. */
  readonly leaving: ReadonlySet<string>;
  /** First the one to give up first. */
  readonly others: Iterator<Candidate<P>, undefined>;
}

interface Candidate<P> {
  readonly process: P;
  /** Of the run that waits for it. Above all orders if there is none. */
  readonly order: number;
  /** Whether nothing runs in it that could go on. */
  readonly isFree: boolean;
  readonly busyUntil: number;
}

/**
 * The one to give up first is one that ends anyway, then come the idle ones, then the one that is idle first. Of
 * the idle ones that whose next run is last or not there, then the longest idle.
 */
function roomOf<P extends Place, W extends Waiting<P>>(state: State<W, P>): Room<P> {
  const leaving = new Set<string>();
  const others: Candidate<P>[] = [];
  for (const process of state.processes) {
    const { domain, idle, isLeaving, isEnding, busyUntil } = process;
    if (isLeaving && !isEnding) leaving.add(domain);
    const order = state.waitingFor(process)?.order ?? Number.MAX_SAFE_INTEGER;
    others.push({ process, order, isFree: isEnding || idle, busyUntil });
  }
  others.sort((a, b) => {
    if (a.isFree !== b.isFree) return a.isFree ? -1 : 1;
    if (!a.isFree) return a.busyUntil - b.busyUntil;
    if (a.process.isEnding !== b.process.isEnding) return a.process.isEnding ? -1 : 1;
    return b.order - a.order || a.process.idleSince - b.process.idleSince;
  });
  return { leaving, others: others.values() as Iterator<Candidate<P>, undefined> };
}

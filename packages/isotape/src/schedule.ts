/** The next run of those that go to one process: of one tenant, or of all if they share one. */
export interface Waiting<P> {
  /** Lower came earlier. */
  readonly order: number;
  /** The process that takes it. None if it needs a new one. */
  readonly process: P | undefined;
  /** Whether that process has heap left for it. */
  readonly fits: boolean;
}

export interface Place {
  readonly idle: boolean;
  readonly idleSince: number;
  /** When it is idle at the latest, but for a few seconds. */
  readonly busyUntil: number;
  /** Whether it is about to be gone. */
  readonly isEnding: boolean;
}

export interface State<W, P> {
  /** In their order. */
  readonly waiting: Iterable<W>;
  readonly processes: Iterable<P>;
  /** How many more runs may run. */
  readonly places: number;
  /** Whether there may be no more processes. */
  readonly full: boolean;
  /** What waits to go to this process. */
  waitingFor(process: P): W | undefined;
}

export type Step<W, P> = { readonly start: W } | { readonly end: P } | undefined;

/**
 * The first thing that helps a waiting run: to start it, or to end an idle process that makes room for it.
 * Goes through the runs in their order, and all is decided anew at each step, so a later run gets only what those
 * before it leave:
 * - one that waits for a process that is about to end keeps its place among those that may run: that takes a moment;
 * - one for which no process is idle is promised one that gets no new runs until it is. Otherwise tenants that
 *   always have a next run would keep theirs for ever. Its place is free for others meanwhile;
 * - one that waits for heap holds back the later ones of its process, or it might wait for ever.
 */
export function nextStep<P extends Place, W extends Waiting<P>>(state: State<W, P>): Step<W, P> {
  let { places } = state;
  const promised = new Set<P>();
  let room: { ending: number; others: P[] } | undefined;
  for (const run of state.waiting) {
    if (places <= 0) return undefined;
    const { process } = run;
    if (process === undefined ? !state.full : run.fits && !promised.has(process)) return { start: run };
    if (process !== undefined) continue;
    room ??= roomOf(state);
    if (room.ending > 0) {
      room.ending--;
      places--;
      continue;
    }
    // A process stays for a run of its own that came before this one.
    let other = room.others.shift();
    while (other !== undefined && nextOrder(state, other) < run.order) other = room.others.shift();
    // Then every process is promised or stays for an earlier run, and no later run can start.
    if (other === undefined) return undefined;
    if (other.idle) return { end: other };
    promised.add(other);
  }
  return undefined;
}

/** How many processes are about to end, and the others: first the one to give up first. */
function roomOf<P extends Place, W extends Waiting<P>>(state: State<W, P>): { ending: number; others: P[] } {
  const all = [...state.processes];
  const others = all.filter((process) => !process.isEnding);
  others.sort((a, b) => {
    if (a.idle !== b.idle) return a.idle ? -1 : 1;
    // Of the idle ones that whose next run is last or not there, then the longest idle.
    if (a.idle) return nextOrder(state, b) - nextOrder(state, a) || a.idleSince - b.idleSince;
    return a.busyUntil - b.busyUntil;
  });
  return { ending: all.length - others.length, others };
}

/** Above all orders if nothing waits for it. */
function nextOrder<P extends Place, W extends Waiting<P>>(state: State<W, P>, process: P): number {
  return state.waitingFor(process)?.order ?? Number.MAX_SAFE_INTEGER;
}

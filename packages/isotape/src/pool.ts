import { addAbortListener } from "node:events";
import { IsotapeError } from "./errors.ts";
import { Line } from "./line.ts";
import { cannotCross, type PoolOptions, type RunRequest } from "./options.ts";
import { inNoContext, ObjectIds, type Owner, WorkerProcess } from "./process.ts";
import { Run } from "./run.ts";
import type { RunResult } from "./types.ts";

/** The pool looks this often, or as often as `idleProcessMs`, for what is late or idle too long. */
const LOOK_MS = 1000;
const LOOK_LEAST_MS = 10;
/** After so many processes that ended before they began it, a run is given up. */
const MOST_HANDED = 3;

interface Tenant {
  readonly waiting: Line<Run>;
  /** Its runs that have a place in a process. */
  running: number;
}

/** Whose programs may share a process: one tenant's, or everybody's. */
class Domain {
  readonly name: string;
  readonly tenants = new Map<string, Tenant>();
  /** Those with a run waiting that are not at their maximum, in the order of that run. */
  readonly ready = new Line<Tenant>();
  /** The one that takes its runs. */
  process: WorkerProcess | undefined;

  constructor(name: string) {
    this.name = name;
  }

  /** Its run that is next. None if each tenant with a run waiting is at its maximum. */
  get next(): Run | undefined {
    return this.ready.first?.waiting.first;
  }
}

/** Decides which run goes to which process, and when. */
export class Pool implements Owner {
  readonly ids = new ObjectIds();
  readonly #options: PoolOptions;
  readonly #binary: string;
  readonly #domains = new Map<string, Domain>();
  /** Those with a `next`, in the order of that run. */
  readonly #ready = new Line<Domain>();
  readonly #processes = new Set<WorkerProcess>();
  /** Accepted and not settled. */
  readonly #runs = new Set<Run>();
  #accepted = 0;
  /** Runs that have a place in a process. */
  #running = 0;
  #updating = false;
  #changed = false;
  #updateSoon: NodeJS.Immediate | undefined;
  #timer: NodeJS.Timeout | undefined;
  #closing: PromiseWithResolvers<void> | undefined;

  constructor(options: PoolOptions, binary: string) {
    this.#options = options;
    this.#binary = binary;
  }

  run(request: RunRequest): Promise<RunResult> {
    if (this.#closing !== undefined) {
      throw new IsotapeError("ISOTAPE_CLOSED", "This Isotape was closed. Make a new one.");
    }
    const run = new Run(request, this.#accepted++);
    const { signal } = request;
    if (signal?.aborted === true) {
      run.endUnstarted();
      return run.result;
    }
    if (signal !== undefined) {
      run.listener = addAbortListener(signal, () => {
        this.#cancel(run);
        // Many may be cancelled at once, and one look is enough for all.
        this.#updateSoon ??= setImmediate(() => this.#update());
      });
    }
    this.#runs.add(run);
    this.#enqueue(run);
    this.#update();
    return run.result;
  }

  close(cancelRuns: boolean): Promise<void> {
    this.#closing ??= Promise.withResolvers<void>();
    if (cancelRuns) for (const run of [...this.#runs]) this.#cancel(run);
    this.#update();
    return this.#closing.promise;
  }

  #cancel(run: Run): void {
    if (run.settled) return;
    if (run.process !== undefined) return run.process.cancel(run);
    const domain = this.#domain(run);
    domain.tenants.get(run.request.tenant)!.waiting.delete(run);
    this.#runs.delete(run);
    this.#refresh(domain, run);
    run.endUnstarted();
  }

  freed(process: WorkerProcess, run: Run): void {
    this.#leavePlace(run);
    this.#update();
    this.#rest(process);
  }

  handBack(run: Run): void {
    if (run.handed < MOST_HANDED) return;
    run.reject(
      new IsotapeError(
        "ISOTAPE_WORKER_START_FAILED",
        `No worker process took the run: ${run.handed}, one after another, were about to end when it came. ` +
          "Nothing of the program ran. Programs of the same process that do not stop at their limit cause this.",
      ),
    );
  }

  leaving(process: WorkerProcess): void {
    const domain = this.#domains.get(process.domain);
    if (domain?.process === process) {
      domain.process = undefined;
      this.#sort(domain);
    }
    this.#update();
  }

  gone(process: WorkerProcess): void {
    this.#processes.delete(process);
    this.#update();
  }

  #domain(run: Run): Domain {
    const name = this.#options.shared ? "" : run.request.tenant;
    let domain = this.#domains.get(name);
    if (domain === undefined) this.#domains.set(name, (domain = new Domain(name)));
    return domain;
  }

  #enqueue(run: Run): void {
    const domain = this.#domain(run);
    const { tenant: name } = run.request;
    let tenant = domain.tenants.get(name);
    if (tenant === undefined) domain.tenants.set(name, (tenant = { waiting: new Line(), running: 0 }));
    tenant.waiting.set(run, run.order);
    this.#refresh(domain, run);
  }

  /** After a change of the run's tenant. */
  #refresh(domain: Domain, { request }: Run): void {
    const tenant = domain.tenants.get(request.tenant)!;
    const { first } = tenant.waiting;
    if (first === undefined || tenant.running >= this.#options.maxRunsPerTenant) domain.ready.delete(tenant);
    else domain.ready.set(tenant, first.order);
    if (tenant.running === 0 && first === undefined) domain.tenants.delete(request.tenant);
    this.#sort(domain);
  }

  /** After a change of its `next` or its process. */
  #sort(domain: Domain): void {
    const { next, process } = domain;
    if (next !== undefined) this.#ready.set(domain, next.order);
    else this.#ready.delete(domain);
    if (domain.tenants.size === 0 && process === undefined) this.#domains.delete(domain.name);
  }

  #leavePlace(run: Run): void {
    const domain = this.#domain(run);
    const tenant = domain.tenants.get(run.request.tenant)!;
    run.process = undefined;
    this.#running--;
    tenant.running--;
    if (run.settled) this.#runs.delete(run);
    else tenant.waiting.set(run, run.order);
    this.#refresh(domain, run);
  }

  /** Starts what can start, and makes room for what cannot. After every change. */
  #update(): void {
    if (this.#updateSoon !== undefined) clearImmediate(this.#updateSoon);
    this.#updateSoon = undefined;
    // Ending a process comes back here.
    this.#changed = true;
    if (this.#updating) return;
    this.#updating = true;
    while (this.#changed) {
      this.#changed = this.#advance();
      if (this.#closing !== undefined) for (const process of this.#processes) this.#rest(process);
    }
    this.#updating = false;
    if (this.#runs.size === 0 && this.#processes.size === 0) this.#closing?.resolve();
  }

  /**
   * Goes through the waiting runs in their order and does the first thing that helps one: starts it, or ends an
   * idle process to make room for it. Whether it did. All is decided anew each time, so a later run gets
   * only what those before it leave:
   * - one that waits for a process that is about to end keeps its place in `maxRuns`: that takes a moment;
   * - one for which no process is idle is promised one that gets no new runs until it is. Otherwise tenants that
   *   always have a next run would keep theirs for ever. Its place is free for others meanwhile;
   * - one that waits for heap holds back the later ones of its process, or it might wait for ever.
   */
  #advance(): boolean {
    let places = this.#options.maxRuns - this.#running;
    const full = this.#processes.size >= this.#options.maxProcesses;
    const promised = new Set<WorkerProcess>();
    let room: { ending: number; others: WorkerProcess[] } | undefined;
    for (const domain of this.#ready) {
      if (places <= 0) return false;
      const { process } = domain;
      const next = domain.next!;
      if (process === undefined ? !full : !promised.has(process) && process.fits(next)) {
        this.#start(domain, next);
        return true;
      }
      if (process !== undefined) continue;
      room ??= this.#room();
      if (room.ending > 0) {
        room.ending--;
        places--;
        continue;
      }
      // A process stays for a run of its own that came before this one.
      let other = room.others.shift();
      while (other !== undefined && this.#nextOrder(other) < next.order) other = room.others.shift();
      // Then every process is promised or stays for an earlier run, and no later run can start.
      if (other === undefined) return false;
      if (other.idle) {
        other.end();
        return true;
      }
      promised.add(other);
    }
    return false;
  }

  /** How many processes are about to end, and the others: first the one to give up first. */
  #room(): { ending: number; others: WorkerProcess[] } {
    const others = [...this.#processes].filter((process) => !process.isEnding);
    const ending = this.#processes.size - others.length;
    others.sort((a, b) => {
      if (a.idle !== b.idle) return a.idle ? -1 : 1;
      // Of the idle ones that whose next run is last or not there, then the longest idle.
      if (a.idle) return this.#nextOrder(b) - this.#nextOrder(a) || a.idleSince - b.idleSince;
      return a.busyUntil - b.busyUntil;
    });
    return { ending, others };
  }

  /** The order of the run that waits to go to this process. Above all orders if there is none. */
  #nextOrder(process: WorkerProcess): number {
    const domain = this.#domains.get(process.domain);
    return (domain?.process === process ? domain.next?.order : undefined) ?? Number.MAX_SAFE_INTEGER;
  }

  #start(domain: Domain, run: Run): void {
    let { process } = domain;
    if (process === undefined) {
      domain.process = process = new WorkerProcess(this.#binary, domain.name, this);
      this.#processes.add(process);
      const often = Math.max(LOOK_LEAST_MS, Math.min(LOOK_MS, this.#options.idleProcessMs));
      this.#timer ??= inNoContext(() => setInterval(this.#look, often).unref());
    }
    const tenant = domain.tenants.get(run.request.tenant)!;
    tenant.waiting.delete(run);
    tenant.running++;
    this.#running++;
    run.process = process;
    try {
      process.start(run);
      this.#refresh(domain, run);
    } catch (error) {
      // Such as a message of 4 GiB. The process has been sent nothing but texts.
      run.reject(cannotCross("The run cannot be sent to a worker process.", error));
      this.#leavePlace(run);
      this.#rest(process);
    }
  }

  /** What becomes of a process that has nothing to do. */
  #rest(process: WorkerProcess): void {
    if (!process.idle || process.isLeaving) return;
    const idleMs = this.#closing === undefined ? this.#options.idleProcessMs : 0;
    if (!this.#endIfUnused(process, idleMs)) process.sleep();
  }

  /** Not one whose tenant has a run waiting, such as for a place in `maxRuns`. */
  #endIfUnused(process: WorkerProcess, idleMs: number): boolean {
    if (!process.idle || process.isLeaving || performance.now() - process.idleSince < idleMs) return false;
    if (this.#nextOrder(process) < Number.MAX_SAFE_INTEGER) return false;
    process.end();
    return true;
  }

  readonly #look = (): void => {
    const now = performance.now();
    for (const process of this.#processes) {
      if (!this.#endIfUnused(process, this.#options.idleProcessMs)) process.check(now);
    }
    if (this.#processes.size > 0) return;
    clearInterval(this.#timer);
    this.#timer = undefined;
  };
}

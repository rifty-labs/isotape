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
  /** The one that takes its runs. */
  process: WorkerProcess | undefined;
  /** Its run that is next. None if each tenant with a run waiting is at its maximum. */
  next: Run | undefined;

  constructor(name: string) {
    this.name = name;
  }

  /** After every change of its tenants. */
  refresh(maxRunsPerTenant: number): void {
    this.next = undefined;
    for (const { waiting, running } of this.tenants.values()) {
      const { first } = waiting;
      if (first === undefined || running >= maxRunsPerTenant) continue;
      if (this.next === undefined || first.order < this.next.order) this.next = first;
    }
  }
}

/** Decides which run goes to which process, and when. */
export class Pool implements Owner {
  readonly ids = new ObjectIds();
  readonly #options: PoolOptions;
  readonly #binary: string;
  readonly #domains = new Map<string, Domain>();
  /** Those whose `next` is a run. */
  readonly #ready = new Set<Domain>();
  readonly #processes = new Set<WorkerProcess>();
  #draining = 0;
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
        // Many may be cancelled at once, and each look costs as much as there are tenants waiting.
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
      this.#forget(domain);
    }
    this.#update();
  }

  gone(process: WorkerProcess): void {
    this.#processes.delete(process);
    if (process.draining) this.#draining--;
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
    tenant.waiting.add(run);
    this.#refresh(domain, run);
  }

  /** After a change of the run's tenant. */
  #refresh(domain: Domain, { request }: Run): void {
    const tenant = domain.tenants.get(request.tenant)!;
    if (tenant.running === 0 && tenant.waiting.first === undefined) domain.tenants.delete(request.tenant);
    domain.refresh(this.#options.maxRunsPerTenant);
    if (domain.next === undefined) this.#ready.delete(domain);
    else this.#ready.add(domain);
    this.#forget(domain);
  }

  #forget(domain: Domain): void {
    if (domain.tenants.size === 0 && domain.process === undefined) this.#domains.delete(domain.name);
  }

  #leavePlace(run: Run): void {
    const domain = this.#domain(run);
    const tenant = domain.tenants.get(run.request.tenant)!;
    run.process = undefined;
    this.#running--;
    tenant.running--;
    if (run.settled) this.#runs.delete(run);
    else tenant.waiting.add(run);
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
      this.#changed = false;
      this.#startRuns();
      this.#makeRoom();
      if (this.#closing !== undefined) for (const process of this.#processes) this.#rest(process);
    }
    this.#updating = false;
    if (this.#runs.size === 0 && this.#processes.size === 0) this.#closing?.resolve();
  }

  #startRuns(): void {
    while (this.#running < this.#options.maxRuns) {
      let first: Domain | undefined;
      for (const domain of this.#ready) {
        if (first !== undefined && first.next!.order < domain.next!.order) continue;
        if (this.#hasPlace(domain)) first = domain;
      }
      if (first === undefined) return;
      this.#start(first, first.next!);
    }
  }

  #hasPlace({ process, next }: Domain): boolean {
    if (process === undefined) return this.#processes.size < this.#options.maxProcesses;
    // A run that has to wait for heap holds back the later ones, or it might wait for ever.
    return !process.draining && process.fits(next!);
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
      // Such as a message of 4 GiB. The process has not been sent anything of it.
      run.reject(cannotCross("The run cannot be sent to a worker process.", error));
      this.#leavePlace(run);
      this.#rest(process);
    }
  }

  /**
   * When runs wait for a process and there may be no more: ends the one idle longest. If none is idle, one
   * gets no new runs until it is. Otherwise tenants that always have a next run would keep theirs for ever.
   */
  #makeRoom(): void {
    const full = this.#processes.size >= this.#options.maxProcesses;
    if (this.#draining === 0 && (!full || this.#ready.size === 0)) return;
    let wanted = 0;
    if (full) for (const { process } of this.#ready) if (process === undefined) wanted++;
    for (const process of this.#processes) if (process.isLeaving) wanted--;
    for (const process of this.#processes) {
      if (!process.draining || process.isLeaving) continue;
      if (wanted > 0) {
        wanted--;
        if (process.idle) process.end();
      } else {
        this.#drain(process, false);
        this.#changed = true;
      }
    }
    for (; wanted > 0; wanted--) {
      let best: WorkerProcess | undefined;
      for (const process of this.#processes) {
        if (process.draining || process.isLeaving) continue;
        if (best === undefined || roomSooner(process, best)) best = process;
      }
      if (best === undefined) return;
      if (best.idle) best.end();
      else this.#drain(best, true);
    }
  }

  #drain(process: WorkerProcess, draining: boolean): void {
    process.draining = draining;
    this.#draining += draining ? 1 : -1;
  }

  /** What becomes of a process that has nothing to do. */
  #rest(process: WorkerProcess): void {
    if (!process.idle || process.isLeaving) return;
    const waited = this.#domains.get(process.domain)?.next !== undefined;
    if (!waited && (this.#closing !== undefined || this.#options.idleProcessMs === 0)) process.end();
    else process.sleep();
  }

  readonly #look = (): void => {
    const now = performance.now();
    for (const process of this.#processes) {
      if (process.idle && !process.isLeaving && now - process.idleSince >= this.#options.idleProcessMs) process.end();
      else process.check(now);
    }
    if (this.#processes.size > 0) return;
    clearInterval(this.#timer);
    this.#timer = undefined;
  };
}

/** Whether `a` is idle for longer, or will be idle first. */
function roomSooner(a: WorkerProcess, b: WorkerProcess): boolean {
  if (a.idle !== b.idle) return a.idle;
  return a.idle ? a.idleSince < b.idleSince : a.busyUntil < b.busyUntil;
}

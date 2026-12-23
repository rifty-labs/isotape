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
  /** Those with a `next` and a process: no more than there may be processes. */
  readonly #housed = new Set<Domain>();
  /** Those with a `next` and no process, in the order of `next`. There may be any number. */
  readonly #unhoused = new Line<Domain>();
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
    if (next !== undefined && process !== undefined) this.#housed.add(domain);
    else this.#housed.delete(domain);
    if (next !== undefined && process === undefined) this.#unhoused.set(domain, next.order);
    else this.#unhoused.delete(domain);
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
      this.#changed = false;
      // First, or a later run would take the process that an earlier one needs the room of.
      this.#makeRoom();
      this.#startRuns();
      if (this.#closing !== undefined) for (const process of this.#processes) this.#rest(process);
    }
    this.#updating = false;
    if (this.#runs.size === 0 && this.#processes.size === 0) this.#closing?.resolve();
  }

  #startRuns(): void {
    while (this.#running < this.#options.maxRuns) {
      let first = this.#processes.size < this.#options.maxProcesses ? this.#unhoused.first : undefined;
      for (const domain of this.#housed) {
        const { process, next } = domain;
        if (first !== undefined && first.next!.order < next!.order) continue;
        // A run that has to wait for heap holds back the later ones, or it might wait for ever.
        if (!process!.draining && process!.fits(next!)) first = domain;
      }
      if (first === undefined) return;
      this.#start(first, first.next!);
      this.#changed = true;
    }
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
   * But a process stays for a run of its own that came before the one that needs room: that one goes first.
   */
  #makeRoom(): void {
    const full = this.#processes.size >= this.#options.maxProcesses;
    if (this.#draining === 0 && (!full || this.#unhoused.size === 0)) return;
    const waiting = this.#unhoused[Symbol.iterator]();
    let first = full ? waiting.next().value : undefined;
    const rest: WorkerProcess[] = [];
    for (const process of this.#processes) {
      if (!process.isLeaving) rest.push(process);
      else if (first !== undefined) first = waiting.next().value;
    }
    const ends: WorkerProcess[] = [];
    // Chosen anew each time: another one may have become idle before the one that was to make room.
    for (const process of rest.sort(roomSooner)) {
      const own = this.#domains.get(process.domain)!.next;
      const goes = first !== undefined && (own === undefined || own.order > first.next!.order);
      if (goes) first = waiting.next().value;
      if (goes && process.idle) ends.push(process);
      else if (goes !== process.draining) {
        process.draining = goes;
        this.#draining += goes ? 1 : -1;
      }
    }
    // It changes who waits.
    for (const process of ends) process.end();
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

/** First the longest idle, then those that get no new runs already, then the one that will be idle first. */
function roomSooner(a: WorkerProcess, b: WorkerProcess): number {
  if (a.idle !== b.idle) return a.idle ? -1 : 1;
  if (a.idle) return a.idleSince - b.idleSince;
  if (a.draining !== b.draining) return a.draining ? -1 : 1;
  return a.busyUntil - b.busyUntil;
}

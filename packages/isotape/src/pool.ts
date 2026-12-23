import { addAbortListener } from "node:events";
import { inNoContext } from "./child.ts";
import { makeEnvironment, type PreparedEnvironment, State, type StateOwner } from "./environment.ts";
import { IsotapeError } from "./errors.ts";
import { Line } from "./line.ts";
import { cannotCross, type PoolOptions, type RunRequest } from "./options.ts";
import { ObjectIds, type Owner, WorkerProcess } from "./process.ts";
import type { Prepare } from "./protocol/index.ts";
import { type Link, Run } from "./run.ts";
import { nextStep, type Step, type Waiting } from "./schedule.ts";
import { Setup } from "./setup.ts";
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
class Domain implements Waiting<WorkerProcess> {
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

  /** The first of all that wait, also of tenants at their maximum. */
  get earliest(): Run | undefined {
    let earliest: Run | undefined;
    for (const { waiting: { first } } of this.tenants.values()) {
      if (first !== undefined && first.order < (earliest?.order ?? Infinity)) earliest = first;
    }
    return earliest;
  }

  /** Of `next`, while there is one. */
  get order(): number {
    return this.next!.order;
  }

  get fits(): boolean {
    return this.process === undefined || this.process.fits(this.next!);
  }
}

/** Hands the runs to processes. Which one next, and when, `nextStep` decides. */
export class Pool implements Owner, StateOwner {
  readonly ids = new ObjectIds();
  readonly #options: PoolOptions;
  readonly #binary: string;
  readonly #domains = new Map<string, Domain>();
  /** Those with a `next`, in the order of that run. */
  readonly #ready = new Line<Domain>();
  /** Until they are gone, so while others take their places there are more than `maxProcesses`. */
  readonly #processes = new Set<WorkerProcess>();
  /** How many of them others take the places of. */
  #replaced = 0;
  /** In the order of `prepare`. The first `maxProcesses` have a process of their own, beside those; the others wait. */
  readonly #setups = new Set<Setup>();
  /** Accepted and not settled. */
  readonly #runs = new Set<Run>();
  #accepted = 0;
  /** Runs that have a place in a process. */
  #running = 0;
  #updating = false;
  #changed = false;
  /** What is wanted, in the order it came. */
  readonly #asked: (() => void)[] = [];
  #updateSoon: NodeJS.Immediate | undefined;
  #timer: NodeJS.Timeout | undefined;
  #closing: PromiseWithResolvers<void> | undefined;

  constructor(options: PoolOptions, binary: string) {
    this.#options = options;
    this.#binary = binary;
  }

  run(request: RunRequest): Promise<RunResult> {
    const run = new Run(request, this.#accepted++);
    const { signal } = request;
    if (signal !== undefined) run.listener = this.#listen(signal, run.link);
    const aborted = signal?.aborted;
    // All before this can throw, or call hooks of the service. One that closes the pool must find the run in
    // `#runs`, or have the run refused; the same goes for one that releases the environment. From here on the run is
    // accepted, and the caller gets its promise.
    const { environment } = request;
    try {
      this.#mustBeOpen();
      environment?.check(this);
    } catch (error) {
      run.unlisten();
      throw error;
    }
    environment?.use();
    this.#runs.add(run);
    this.#ask(() => this.#enqueue(run));
    if (aborted) this.#ask(() => this.#cancel(run));
    this.update();
    return run.result;
  }

  async prepare(request: Prepare): Promise<PreparedEnvironment> {
    this.#mustBeOpen();
    const setup = new Setup(this.#binary, request, () => {
      this.#setups.delete(setup);
      this.update();
    });
    // Again: a hook of the service may have closed the pool meanwhile.
    this.#mustBeOpen();
    this.#setups.add(setup);
    this.update();
    const { bytes, output } = await setup.result;
    return makeEnvironment(new State(this.ids.take(), bytes, this), output);
  }

  /** The service has released it. Runs accepted with it keep it. */
  released(state: State): void {
    this.#ask(() => state.letGo());
    this.update();
  }

  #mustBeOpen(): void {
    if (this.#closing === undefined) return;
    throw new IsotapeError("ISOTAPE_CLOSED", "This Isotape was closed. Make a new one.");
  }

  close(cancelRuns: boolean): Promise<void> {
    const closing = Promise.withResolvers<void>();
    this.#closing ??= closing;
    if (cancelRuns) {
      this.#ask(() => {
        for (const run of [...this.#runs]) this.#cancel(run);
        for (const setup of this.#setups) setup.cancel();
      });
    }
    this.update();
    return this.#closing.promise;
  }

  /** Apart from `run`: the signal may live on and keep the listener, which must hold nothing of a settled run. */
  #listen(signal: AbortSignal, link: Link): Disposable {
    return addAbortListener(signal, () => {
      const { run } = link;
      // Settled, or not accepted yet: `aborted` in `run` tells.
      if (run === undefined || !this.#runs.has(run)) return;
      this.#ask(() => this.#cancel(run));
      // Many may be cancelled at once, and one look is enough for all.
      this.#updateSoon ??= setImmediate(() => this.update());
    });
  }

  #cancel(run: Run): void {
    if (!run.settled) this.#drop(run);
  }

  /** Nothing of it runs from now on. If it was rejected, that stands. */
  #drop(run: Run): void {
    if (run.process !== undefined) return run.process.cancel(run);
    const domain = this.#domain(run);
    domain.tenants.get(run.request.tenant)!.waiting.delete(run);
    this.#forget(run);
    this.#refresh(domain, run);
    run.endUnstarted();
  }

  freed(process: WorkerProcess, run: Run): void {
    const wasUpdating = this.#updating;
    // It may let go of a state, and Node calls hooks of the service at the write that tells the worker. What these ask
    // for has to wait until all counts agree again.
    this.#updating = true;
    try {
      this.#leavePlace(process, run);
    } finally {
      this.#updating = wasUpdating;
    }
    this.update();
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
    this.update();
  }

  gone(process: WorkerProcess): void {
    this.#processes.delete(process);
    const { predecessor, successor } = process;
    if (successor !== undefined) {
      this.#replaced--;
      successor.predecessor = undefined;
      this.#ask(() => successor.launch());
    } else if (predecessor !== undefined) {
      // It ended before it began, so nothing waits for its end. The next one may have the place.
      this.#replaced--;
      predecessor.successor = undefined;
    }
    this.update();
  }

  moved(): void {
    this.update();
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

  #leavePlace(process: WorkerProcess, run: Run): void {
    const domain = this.#domain(run);
    const tenant = domain.tenants.get(run.request.tenant)!;
    run.process = undefined;
    this.#running--;
    tenant.running--;
    if (run.settled) this.#forget(run);
    else tenant.waiting.set(run, run.order);
    this.#refresh(domain, run);
    // One that waits for its launch exists only for the runs it has. Its place goes to the next in line, which need
    // not be of the same tenant.
    if (process.idle && !process.isLaunched) process.end();
  }

  #forget(run: Run): void {
    this.#runs.delete(run);
    run.request.environment?.unuse();
  }

  /**
   * Does it now, or after the step the pool is in the middle of. Node calls listeners of the service from many
   * places, such as `spawn` and each new timer or promise, and these may call any method of `Isotape`, release
   * an environment or cancel a run.
   */
  #ask(change: () => void): void {
    this.#asked.push(change);
    if (this.#updating) this.#changed = true;
    else this.#workOff();
  }

  #workOff(): void {
    this.#updating = true;
    try {
      while (this.#asked.length > 0) this.#asked.shift()!();
    } finally {
      this.#updating = false;
    }
  }

  /**
   * Starts what can start, and makes room for what cannot. After every change. Not private, so that the tests can
   * look at `state` each time.
   */
  update(): void {
    if (this.#updateSoon !== undefined) clearImmediate(this.#updateSoon);
    this.#updateSoon = undefined;
    // Ending a process comes back here.
    this.#changed = true;
    if (this.#updating) return;
    this.#updating = true;
    try {
      while (this.#changed) {
        this.#changed = false;
        while (this.#asked.length > 0) this.#asked.shift()!();
        // One thing at a time: what was asked for meanwhile, such as `close`, comes before the next.
        if (this.#startSetup() || this.#advance()) this.#changed = true;
        if (this.#closing !== undefined) for (const process of this.#processes) this.#rest(process);
      }
    } finally {
      // Whatever fails goes to the caller, and must not be the last thing the pool does.
      this.#updating = false;
    }
    if (this.#runs.size + this.#processes.size + this.#setups.size === 0) this.#closing?.resolve();
  }

  /** Whether there was one to start. */
  #startSetup(): boolean {
    let room = this.#options.maxProcesses;
    for (const setup of this.#setups) {
      if (room-- === 0) return false;
      if (setup.isStarted) continue;
      try {
        this.#keepLooking();
        setup.start();
      } catch (error) {
        setup.fail(error);
      }
      return true;
    }
    return false;
  }

  #next(): Step<Domain, WorkerProcess> | undefined {
    return nextStep<WorkerProcess, Domain>({
      waiting: this.#ready,
      processes: this.#replaceable(),
      places: this.#options.maxRuns - this.#running,
      full: this.#processes.size - this.#replaced >= this.#options.maxProcesses,
      waitingFor: this.#waitingFor,
    });
  }

  /** For the tests: test/holds.ts has what must be true of it after every step. */
  get state() {
    return {
      options: this.#options,
      domains: this.#domains,
      ready: this.#ready,
      processes: this.#processes,
      replaced: this.#replaced,
      setups: this.#setups,
      runs: this.#runs,
      running: this.#running,
      isUpdating: this.#updating,
      asked: this.#asked.length,
      isUpdatingSoon: this.#updateSoon !== undefined,
      isClosing: this.#closing !== undefined,
      isLooking: this.#timer !== undefined,
      next: () => this.#next(),
      waitingFor: this.#waitingFor,
    };
  }

  /** Whether there was something to do. */
  #advance(): boolean {
    const step = this.#next();
    if (step === undefined) return false;
    const run = step.run.next!;
    try {
      this.#start(step.run, step.instead);
    } catch (error) {
      if (run.settled) throw error;
      // It goes to the caller it is about, who may try again: so nothing of the run may happen later.
      run.reject(error);
      this.#drop(run);
    }
    return true;
  }

  *#replaceable(): Generator<WorkerProcess> {
    for (const process of this.#processes) if (process.successor === undefined) yield process;
  }

  readonly #waitingFor = (process: WorkerProcess): Run | undefined => {
    const domain = this.#domains.get(process.domain);
    return domain?.process === process ? domain.earliest : undefined;
  };

  #start(domain: Domain, instead: WorkerProcess | undefined): void {
    const run = domain.next!;
    this.#keepLooking();
    let { process } = domain;
    const isNew = process === undefined;
    if (process === undefined) {
      domain.process = process = new WorkerProcess(this.#binary, domain.name, this);
      this.#processes.add(process);
      if (instead !== undefined) {
        instead.successor = process;
        process.predecessor = instead;
        this.#replaced++;
      }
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
      // Such as a message that is too large. The process has been sent nothing but texts.
      run.reject(cannotCross("The run cannot be sent to a worker process.", error));
      this.#leavePlace(process, run);
      this.#rest(process);
    }
    if (!isNew || process.isEnding) return;
    if (instead === undefined) process.launch();
    else instead.end();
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
    if (this.#waitingFor(process) !== undefined) return false;
    process.end();
    return true;
  }

  #keepLooking(): void {
    const often = Math.max(LOOK_LEAST_MS, Math.min(LOOK_MS, this.#options.idleProcessMs));
    this.#timer ??= inNoContext(() => setInterval(this.#look, often).unref());
  }

  readonly #look = (): void => {
    const now = performance.now();
    for (const process of this.#processes) {
      if (!this.#endIfUnused(process, this.#options.idleProcessMs)) process.check(now);
    }
    for (const setup of this.#setups) setup.check(now);
    if (this.#processes.size + this.#setups.size > 0) return;
    clearInterval(this.#timer);
    this.#timer = undefined;
  };
}

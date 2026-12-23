import { addAbortListener } from "node:events";
import { IsotapeError } from "./errors.ts";
import { cannotCross, type PoolOptions, type RunRequest } from "./options.ts";
import { inNoContext, ObjectIds, type Owner, WorkerProcess } from "./process.ts";
import { type Link, Run } from "./run.ts";
import { domainOf, nextStep, type Step, Turns } from "./schedule.ts";
import type { RunResult } from "./types.ts";

/** The pool looks this often, or as often as `idleProcessMs`, for what is late or idle too long. */
const LOOK_MS = 1000;
const LOOK_LEAST_MS = 10;
/** After so many processes that ended before they began it, a run is given up. */
const MOST_HANDED = 3;

/** Hands the runs to processes. Which one next, and when, `nextStep` decides. */
export class Pool implements Owner {
  readonly ids = new ObjectIds();
  readonly #options: PoolOptions;
  readonly #binary: string;
  readonly #turns = new Turns<Run, WorkerProcess>();
  /** Until they are gone, so while others take their places there are more than `maxProcesses`. */
  readonly #processes = new Set<WorkerProcess>();
  /** Accepted and not settled. */
  readonly #runs = new Set<Run>();
  #accepted = 0;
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
    // `#runs`, or have the run refused. From here on the run is accepted, and the caller gets its promise.
    if (this.#closing !== undefined) {
      run.unlisten();
      throw new IsotapeError("ISOTAPE_CLOSED", "This Isotape was closed. Make a new one.");
    }
    this.#runs.add(run);
    this.#ask(() => this.#turns.wait(run));
    if (aborted) this.#ask(() => this.#cancel(run));
    this.update();
    return run.result;
  }

  close(cancelRuns: boolean): Promise<void> {
    const closing = Promise.withResolvers<void>();
    this.#closing ??= closing;
    if (cancelRuns) this.#ask(() => [...this.#runs].forEach((run) => this.#cancel(run)));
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
    this.#turns.withdraw(run);
    this.#runs.delete(run);
    run.endUnstarted();
  }

  freed(process: WorkerProcess, run: Run): void {
    this.#leavePlace(process, run);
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
    const { open } = this.#turns;
    if (open.get(process.domain) === process) open.delete(process.domain);
    this.update();
  }

  gone(process: WorkerProcess): void {
    this.#processes.delete(process);
    const { predecessor, successor } = process;
    if (successor !== undefined) {
      successor.predecessor = undefined;
      this.#ask(() => successor.launch());
    } else if (predecessor !== undefined) {
      // It ended before it began, so nothing waits for its end. The next one may have the place.
      predecessor.successor = undefined;
    }
    this.update();
  }

  moved(): void {
    this.update();
  }

  #leavePlace(process: WorkerProcess, run: Run): void {
    run.process = undefined;
    this.#turns.left(run);
    if (run.settled) this.#runs.delete(run);
    else this.#turns.wait(run);
    this.#endIfNeverUsed(process);
  }

  /**
   * One that waits for its launch exists only for the runs it has. Its place goes to the next in line, which need not
   * be of the same tenant.
   */
  #endIfNeverUsed(process: WorkerProcess): void {
    if (process.idle && !process.isLaunched) process.end();
  }

  /**
   * Does it now, or after the step the pool is in the middle of. Node calls listeners of the service from many
   * places, such as `spawn` and each new timer or promise, and these may call `run` and `close` or cancel a run.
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
        if (this.#advance()) this.#changed = true;
        if (this.#closing !== undefined) for (const process of this.#processes) this.#rest(process);
      }
    } finally {
      // Whatever fails goes to the caller, and must not be the last thing the pool does.
      this.#updating = false;
    }
    if (this.#runs.size === 0 && this.#processes.size === 0) this.#closing?.resolve();
  }

  #next(): Step<Run, WorkerProcess> | undefined {
    return nextStep(this.#options, this.#turns, this.#processes);
  }

  /** For the tests: test/holds.ts has what must be true of it after every step. */
  get state() {
    return {
      options: this.#options,
      turns: this.#turns,
      processes: this.#processes,
      runs: this.#runs,
      isUpdating: this.#updating,
      asked: this.#asked.length,
      isUpdatingSoon: this.#updateSoon !== undefined,
      isClosing: this.#closing !== undefined,
      isLooking: this.#timer !== undefined,
      next: () => this.#next(),
    };
  }

  /** Whether there was something to do. */
  #advance(): boolean {
    const step = this.#next();
    if (step === undefined) return false;
    const run = step.tenant.next!;
    try {
      this.#start(run, step.instead);
    } catch (error) {
      if (run.settled) throw error;
      // It goes to the caller it is about, who may try again: so nothing of the run may happen later.
      run.reject(error);
      this.#drop(run);
    }
    return true;
  }

  #start(run: Run, instead: WorkerProcess | undefined): void {
    const often = Math.max(LOOK_LEAST_MS, Math.min(LOOK_MS, this.#options.idleProcessMs));
    this.#timer ??= inNoContext(() => setInterval(this.#look, often).unref());
    const domain = domainOf(run.request.tenant, this.#options);
    let process = this.#turns.open.get(domain);
    const isNew = process === undefined;
    if (process === undefined) {
      process = new WorkerProcess(this.#binary, domain, this);
      this.#turns.open.set(domain, process);
      this.#processes.add(process);
      if (instead !== undefined) {
        instead.successor = process;
        process.predecessor = instead;
      }
    }
    try {
      process.start(run);
      run.process = process;
      this.#turns.started(run);
    } catch (error) {
      // Such as a message of 4 GiB. The process has been sent nothing but texts. It costs the tenant no turn.
      run.reject(cannotCross("The run cannot be sent to a worker process.", error));
      this.#drop(run);
      this.#endIfNeverUsed(process);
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
    const { line, tenants } = this.#turns;
    if (this.#options.shared ? line.size > 0 : tenants.get(process.domain)?.next !== undefined) return false;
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

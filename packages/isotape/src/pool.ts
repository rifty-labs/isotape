import { EventEmitter } from "node:events"; // Not `{ addAbortListener }`: Node before 18.18 and 20.5 has none, as in process.ts.
import { makeEnvironment, type PreparedEnvironment, State } from "./environment.ts";
import { IsotapeError } from "./errors.ts";
import type { Held, HeldOwner } from "./held.ts";
import type { Keeper } from "./kept.ts";
import { cannotCross, type PoolOptions, type PrepareRequest, type RunRequest } from "./options.ts";
import { ObjectIds, type Owner, WorkerProcess } from "./process.ts";
import { inNoContext } from "./launch.ts";
import type { Prepare } from "./protocol/index.ts";
import { type Link, Run } from "./run.ts";
import { domainOf, handedBack, MOST_HANDED_BACK, nextStep, type Step, Turns } from "./schedule.ts";
import { cancelled, type Prepared, Setup } from "./setup.ts";
import { makeSharedBytes, Shared, type SharedBytes } from "./shared-bytes.ts";
import { type Ahead, Spare } from "./spare.ts";
import type { Starter } from "./starter.ts";
import type { Counts, RunResult } from "./types.ts";
import { numberOf } from "./tenant-number.ts";

/** The pool looks this often, or as often as `idleProcessMs`, for what is late or idle too long. */
const LOOK_MS = 1000;
const LOOK_LEAST_MS = 10;
/** After a spare process that broke before a tenant came, there is none for so long: the next one may break too. */
const SPARE_BROKE_MS = 10_000;
/** So long the first runs of a tenant that has just got its process hold back the next spare one. */
const FIRST_RUNS_MS = 1000;

/** Hands the runs to processes. Which one next, and when, `nextStep` decides. */
export class Pool implements Owner, HeldOwner {
  readonly ids = new ObjectIds();
  readonly #options: PoolOptions;
  readonly #starter: Starter;
  /** Only with `cacheDirectory`. */
  readonly #keeper: Keeper | undefined;
  readonly #turns = new Turns<Run, WorkerProcess>();
  /** Until they are gone, so while others take their places there are more than `mostProcesses`. */
  readonly #processes = new Set<WorkerProcess>();
  /** In the order of `prepare`. The first `maxProcesses` have a process of their own, beside those; the others wait. */
  readonly #setups = new Set<Setup>();
  /** Calls of `prepare` that have not settled. */
  #preparing = 0;
  /** The one that belongs to nobody, for the next tenant without a process. It is there beside the `maxProcesses` places. */
  #spare: Spare | undefined;
  /** When the last one broke that nobody had yet, or that was not up yet. */
  #spareBrokeAt = -Infinity;
  /**
   * Runs whose spare process never was up, until they are in another one. There is no spare one meanwhile, so that is
   * one started for their tenant.
   */
  readonly #owed = new Set<Run>();
  #spareSoon: NodeJS.Immediate | undefined;
  /**
   * What the last tenant that got a new process began with, if that is an environment that is kept ready for new tenants. The next
   * spare process loads it.
   */
  #ahead: Ahead | undefined;
  /** When a run was last given to a process. */
  #lastStart = -Infinity;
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
  /** With `cancelRuns`. */
  #isCancelled = false;

  /** Three numbers for `counts`. */
  #begun = 0;
  #started = 0;
  #endedForOthers = 0;

  constructor(options: PoolOptions, starter: Starter, keeper?: Keeper) {
    this.#options = options;
    this.#starter = starter;
    this.#keeper = keeper;
  }

  run(request: RunRequest): Promise<RunResult> {
    const run = new Run(request, this.#accepted++);
    run.keepReady = request.environment?.keepReady ?? this.#options.keepReady;
    const { signal } = request;
    if (signal !== undefined) run.listener = this.#listen(signal, run.link);
    const aborted = signal?.aborted;
    // All before this can throw, or call hooks of the service. One that closes the pool must find the run in
    // `#runs`, or have the run refused; the same goes for one that releases what the run needs. From here on the run is
    // accepted, and the caller gets its promise.
    const { environment, sharedBytes } = request;
    try {
      this.#mustBeOpen();
      environment?.check(this);
      if (sharedBytes !== undefined) for (const shared of sharedBytes) shared.check(this);
    } catch (error) {
      run.unlisten();
      throw error;
    }
    environment?.use();
    if (sharedBytes !== undefined) for (const shared of sharedBytes) shared.use();
    this.#runs.add(run);
    this.#begun++;
    let changed = true;
    this.#ask(() => {
      const tenant = this.#turns.wait(run);
      // Only the first waiting run below the tenant's maximum can give nextStep a new choice.
      // Check after insertion: a hook may have put a later run in line first.
      changed = tenant.next === run && tenant.running < this.#options.maxRunsPerTenant;
    });
    if (aborted) this.#ask(() => this.#cancel(run));
    this.update(aborted || changed);
    // From here on the caller may change what was given. If a process has the run, it has the bytes, too.
    if (run.process === undefined && !run.settled) this.#copyInput(run);
    return run.result;
  }

  #copyInput(run: Run): void {
    try {
      run.request.input.whole();
    } catch (error) {
      run.reject(cannotCross("The input cannot be sent to the program.", error));
      this.#ask(() => this.#drop(run));
      this.update();
    }
  }

  async prepare(request: PrepareRequest): Promise<PreparedEnvironment> {
    this.#mustBeOpen();
    // From here on it is accepted, and `close` waits for it: it may read or write a file before and after its setup.
    this.#preparing++;
    try {
      const setUp = () => this.#setUp(request);
      const { bytes, output } = await (this.#keeper === undefined ? setUp() : this.#keeper.get(request, setUp));
      if (this.#isCancelled) throw cancelled();
      // A service that wants nothing gets nothing.
      const { keepReady: ours } = this.#options;
      const state = new State(bytes, this, ours === "nothing" ? ours : (request.keepReady ?? ours));
      state.warnIfTooLarge();
      return makeEnvironment(state, output);
    } finally {
      this.#preparing--;
      this.update();
    }
  }

  #setUp(request: Prepare): Promise<Prepared> {
    const setup = new Setup(this.#starter, request, () => {
      this.#setups.delete(setup);
      this.update();
    });
    // Asked last: a hook of the service may have closed the pool meanwhile.
    if (this.#isCancelled) throw cancelled();
    this.#setups.add(setup);
    this.update();
    return setup.result;
  }

  /** Starts nothing: a process gets them with the first run that needs them. */
  shareBytes(copy: () => Uint8Array): SharedBytes {
    // First: nobody wants a large copy that is of no use.
    this.#mustBeOpen();
    return makeSharedBytes(new Shared(copy(), this));
  }

  /** The service has released it. Runs accepted with it keep it. */
  released(held: Held): void {
    if (held === this.#ahead?.state) this.#ahead = undefined;
    this.#ask(() => held.letGo());
    this.update();
  }

  #mustBeOpen(): void {
    if (this.#closing === undefined) return;
    throw new IsotapeError("ISOTAPE_CLOSED", "This Isotape was closed. Make a new one.");
  }

  close(cancelRuns: boolean): Promise<void> {
    const closing = Promise.withResolvers<void>();
    this.#closing ??= closing;
    this.#ahead = undefined;
    if (cancelRuns) {
      this.#isCancelled = true;
      this.#keeper?.cancel();
      for (const run of this.#runs) run.unwanted = true;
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
    return EventEmitter.addAbortListener(signal, () => {
      const { run } = link;
      // Settled, or not accepted yet: `aborted` in `run` tells.
      if (run === undefined || !this.#runs.has(run)) return;
      run.unwanted = true;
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
    this.#forget(run);
    run.endUnstarted();
  }

  freed(process: WorkerProcess, run: Run, stays: boolean): void {
    // It may let go of a state, and tell the worker.
    this.step(() => this.#leavePlace(process, run, stays));
    this.#rest(process);
  }

  back(tenant: string): void {
    this.#turns.back(tenant);
    this.update();
  }

  step(change: () => void): void {
    const wasUpdating = this.#updating;
    this.#updating = true;
    try {
      change();
    } finally {
      this.#updating = wasUpdating;
    }
    this.update();
  }

  handBack(run: Run, wasUp: boolean): void {
    if (!wasUp) {
      this.#owed.add(run);
      run.neverUp++;
      return;
    }
    const times = handedBack(run);
    if (times <= MOST_HANDED_BACK) return;
    // The last one was for this run alone, so no program can have caused it.
    run.reject(
      new IsotapeError(
        "ISOTAPE_WORKER_START_FAILED",
        `No worker process took the run: ${times}, one after another, were about to end when it came or had no room for ` +
          "it, and the last had no other run. Nothing of the program ran. This is a mistake in isotape: please report it.",
      ),
    );
  }

  leaving(process: WorkerProcess): void {
    this.#turns.closes(process);
    this.#mark(process);
    this.update();
  }

  gone(process: WorkerProcess): void {
    // Here and not with its runs: they may all be cancelled.
    if (process.isSpareStart && !process.wasUnused) this.#spareBrokeAt = performance.now();
    this.#processes.delete(process);
    this.#mark(process);
    const { predecessor, successor } = process;
    if (successor !== undefined) {
      successor.predecessor = undefined;
      this.#ask(() => this.#launch(successor));
    } else if (predecessor !== undefined) {
      // It ended before it began, so nothing waits for its end. The next one may have the place.
      predecessor.successor = undefined;
    }
    this.update();
  }

  moved(): void {
    this.update();
  }

  /**
   * Its other runs may do the same, and are in processes of all since before it was separated. Those beside them stay with them,
   * but nobody new comes there. Nor to the process that has lost the program, also if a worker does not say so itself. Runs that
   * were not sent yet go to processes of their own, and stay there if they have one already.
   */
  hasLost(tenant: string): void {
    if (!this.#options.shared) return;
    for (const process of this.#processes) {
      if (!process.isForOne && !process.handsBackAllOf(tenant)) process.takesNoMore();
    }
  }

  separate(tenants: Iterable<number>): void {
    if (this.#options.shared) this.#turns.separated.add(tenants);
  }

  ranAlone(tenant: string, isWell: boolean): void {
    // With processes of its own a tenant harms nobody else.
    if (this.#options.shared) this.#turns.separated.ranAlone(numberOf(tenant), isWell);
  }

  /** A process is worn out, or one that was is gone. In a process of one tenant there is nobody to keep from it. */
  #mark({ wornBy }: WorkerProcess): void {
    if (!this.#options.shared || wornBy === undefined) return;
    const marked = new Set<number>();
    for (const { wornBy } of this.#processes) if (wornBy !== undefined) marked.add(wornBy);
    this.#turns.marked = marked;
  }

  #leavePlace(process: WorkerProcess, run: Run, stays: boolean): void {
    run.process = undefined;
    this.#turns.left(run, stays);
    if (run.settled) this.#forget(run);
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

  #forget(run: Run): void {
    this.#runs.delete(run);
    this.#owed.delete(run);
    run.request.environment?.unuse();
    if (run.sharedBytes !== undefined) for (const shared of run.sharedBytes) shared.unuse();
  }

  /**
   * Does it now, or after the step the pool is in the middle of. Node calls listeners of the service from many
   * places, such as the start of a process and each new timer or promise, and these may call any method of `Isotape`, release
   * an environment or shared bytes, or cancel a run.
   */
  #ask(change: () => void): void {
    this.#asked.push(change);
    if (this.#updating) this.#changed = true;
    else this.#workOff();
  }

  /** Also what is asked for meanwhile. Not by `shift`: that moves all that wait, and one signal can cancel thousands of runs. */
  #doAsked(): void {
    if (this.#asked.length === 0) return;
    let done = 0;
    try {
      while (done < this.#asked.length) this.#asked[done++]!();
    } finally {
      this.#asked.splice(0, done);
    }
  }

  #workOff(): void {
    this.#updating = true;
    try {
      this.#doAsked();
    } finally {
      this.#updating = false;
    }
  }

  /**
   * Starts what can start. After every change. Not private, so that the tests can
   * look at `state` each time.
   */
  update(changed = true): void {
    // Even when the new run must wait, finish any deferred cancellation and check for a spare below.
    this.#changed ||= changed || this.#updateSoon !== undefined;
    if (this.#updateSoon !== undefined) clearImmediate(this.#updateSoon);
    this.#updateSoon = undefined;
    if (this.#updating) return;
    this.#updating = true;
    try {
      while (this.#changed) {
        this.#changed = false;
        this.#doAsked();
        // One thing at a time: what was asked for meanwhile, such as `close`, comes before the next.
        if (this.#startSetup() || this.#advance()) this.#changed = true;
        if (this.#closing !== undefined) for (const process of this.#processes) this.#rest(process);
      }
    } finally {
      // Whatever fails goes to the caller, and must not be the last thing the pool does.
      this.#updating = false;
    }
    if (this.#closing !== undefined) this.#spare?.retire();
    if (this.#runs.size + this.#processes.size + this.#setups.size + this.#preparing === 0 && this.#spare === undefined) {
      this.#closing?.resolve(this.#starter.close());
    }
    // Not now: what a run has just given should reach the service first.
    if (this.#spareSoon === undefined && this.#wantsSpare()) {
      this.#spareSoon = setImmediate(() => this.#makeSpare()).unref();
    }
  }

  /**
   * Whether it is time to start a spare process. There is one more than there are places at most, so not while there is one
   * already, such as one that was ended for the last spare one. Starting one takes a processor from those that work, so it
   * waits until the first runs in each tenant's process are over or have gone on for a while: whoever has just been
   * given the spare one does not pay for the next. Runs that wait do not put it off, or one tenant that always has some
   * would keep it from all.
   */
  #wantsSpare(): boolean {
    const { maxProcesses, keepReady, idleProcessMs, shared } = this.#options;
    // All tenants of a shared process have it already. And with `idleProcessMs: 0` nothing is to be idle.
    if (shared || keepReady === "nothing" || this.#closing !== undefined || this.#spare !== undefined) return false;
    if (this.#processes.size === 0 || this.#processes.size > maxProcesses || this.#owed.size > 0) return false;
    const now = performance.now();
    if (now - this.#spareBrokeAt < SPARE_BROKE_MS || now - this.#lastStart >= idleProcessMs) return false;
    for (const { isReady, isNew, since } of this.#processes) {
      if (!isReady || (isNew && now - since < FIRST_RUNS_MS)) return false;
    }
    return true;
  }

  #makeSpare(): void {
    this.#spareSoon = undefined;
    // Node calls hooks of the service on the way.
    if (this.#wantsSpare()) {
      this.step(() => {
        const spare = new Spare(this.#starter, (broke, had) => {
          this.#spare = undefined;
          if (broke) {
            this.#spareBrokeAt = performance.now();
            // That environment may be why, and would be loaded again each time. So it waits for another tenant to begin from it.
            if (had !== undefined && this.#ahead?.state === had) this.#ahead = undefined;
          }
          this.update();
        }, () => this.#ahead);
        this.#spare = spare;
        this.#launch(spare);
      });
    }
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

  /**
   * The spare one, if the first run of a tenant may have it. For a run that is to be alone only if it is up: such a run has been handed back
   * again and again already, and could wait there for one that hangs.
   */
  #spareFor({ request: { environment } }: Run, isAlone: boolean): Spare | undefined {
    const spare = this.#spare;
    return spare?.isFor(environment) && (!isAlone || spare.isReady) ? spare : undefined;
  }

  get counts(): Counts {
    return { runs: this.#begun, processesStarted: this.#started, processesEndedForOthers: this.#endedForOthers };
  }

  /** For the tests: test/holds.ts has what must be true of it after every step. */
  get state() {
    return {
      options: this.#options,
      turns: this.#turns,
      processes: this.#processes,
      spare: this.#spare,
      setups: this.#setups,
      runs: this.#runs,
      isUpdating: this.#updating,
      asked: this.#asked.length,
      isUpdatingSoon: this.#updateSoon !== undefined,
      isClosing: this.#closing !== undefined,
      isLooking: this.#timer !== undefined,
      next: () => nextStep(this.#options, this.#turns, this.#processes),
    };
  }

  /** Whether there was something to do. */
  #advance(): boolean {
    const step = nextStep(this.#options, this.#turns, this.#processes);
    if (step === undefined) return false;
    if ("keep" in step) {
      this.#turns.kept = step.keep;
      return true;
    }
    if (step.instead?.isSpareStart) {
      // From now on it is beside the others, and the run need not wait for its end.
      this.#endedForOthers++;
      step.instead.end();
      return true;
    }
    const run = step.tenant.next!;
    try {
      this.#start(run, step);
    } catch (error) {
      if (run.settled) throw error;
      // It goes to the caller it is about, who may try again: so nothing of the run may happen later.
      run.reject(error);
      this.#drop(run);
    }
    return true;
  }

  #start(run: Run, { process: open, isAlone, instead }: Step<Run, WorkerProcess>): void {
    this.#keepLooking();
    this.#lastStart = performance.now();
    let process = open;
    const isNew = process === undefined;
    if (process === undefined) {
      const domain = domainOf(run.request.tenant, this.#options);
      const spare = this.#spareFor(run, isAlone);
      const { shared, mostTenants, textRoom } = this.#options;
      process = new WorkerProcess(this.#starter, shared, domain, this, spare, isAlone, mostTenants, textRoom);
      if (spare !== undefined) this.#spare = undefined;
      if (!isAlone) this.#turns.opens(process);
      this.#processes.add(process);
      if (spare?.isReady) process.givenNow();
      // The spare one is there already, and has nothing to wait for.
      if (instead !== undefined && spare === undefined) {
        instead.successor = process;
        process.predecessor = instead;
      }
    }
    try {
      process.start(run);
      run.process = process;
      this.#owed.delete(run);
      this.#turns.started(run);
      this.#noteAhead(process);
    } catch (error) {
      // Such as a message that is too large. The process has been sent nothing of the run but its
      // state and shared bytes, which stay for the next one. It costs the tenant no turn.
      run.reject(cannotCross("The run cannot be sent to a worker process.", error));
      this.#drop(run);
      // Nobody is driven out for it.
      if (isAlone || instead !== undefined) process.end();
      this.#endIfNeverUsed(process);
      this.#rest(process);
    }
    if (!isNew || process.isEnding) return;
    if (instead !== undefined) {
      // One that ends already does so for another reason.
      if (!instead.isEnding) this.#endedForOthers++;
      instead.end();
    } else if (!process.isLaunched) this.#launch(process);
  }

  #launch(process: WorkerProcess | Spare): void {
    process.launch();
    // Not if it was ended before it began.
    if (!process.isLaunched) return;
    this.#started++;
    if (process instanceof Spare) return;
    // Only now: a run that cannot be sent, or is cancelled while its process waits for a place, drives out nobody.
    this.#spare?.passOver();
    this.#noteAhead(process);
  }

  /**
   * The next spare one loads what the first run in this process began with. Called whenever that may be known: it is as soon as the
   * process is launched and has a run. Those that were cancelled before that, or could not be sent, are not among its runs and say nothing.
   */
  #noteAhead(process: WorkerProcess): void {
    if (process.isNoted || !process.isLaunched) return;
    const [first] = process.runs;
    if (first === undefined) return;
    process.isNoted = true;
    const { environment: state, limits } = first.request;
    // One that was released serves the runs called before that, and nobody new.
    const isForNext = state?.isForNewTenants && !state.isReleased && this.#closing === undefined;
    this.#ahead = isForNext ? { state, limits } : undefined;
  }

  /** What becomes of a process that has nothing to do. */
  #rest(process: WorkerProcess): void {
    if (!process.idle || process.isLeaving) return;
    const idleMs = this.#closing === undefined ? this.#options.idleProcessMs : 0;
    if (!this.#endIfUnused(process, idleMs)) process.sleep();
  }

  /**
   * Not the only one that takes runs of a tenant that has some waiting, such as for a place in `maxRuns`. Of several that take
   * those of all the oldest with room gets the next run, so one that is idle for so long is not needed.
   */
  #endIfUnused(process: WorkerProcess, idleMs: number): boolean {
    if (!process.idle || process.isLeaving || performance.now() - process.idleSince < idleMs) return false;
    const { line, tenants, open } = this.#turns;
    const isAwaited = this.#options.shared ? line.size > 0 : tenants.get(process.domain)?.next !== undefined;
    if (isAwaited && open.get(process.domain)?.length === 1) return false;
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
    if (now - this.#lastStart >= this.#options.idleProcessMs) this.#spare?.retire();
    this.#spare?.check(now);
    this.#starter.check(now);
    this.#turns.separated.forget(now);
    this.#makeSpare();
    if (this.#processes.size + this.#setups.size > 0 || this.#spare !== undefined) return;
    clearInterval(this.#timer);
    this.#timer = undefined;
  };
}

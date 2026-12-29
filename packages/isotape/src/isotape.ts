import { workerBinary } from "./binary.ts";
import type { PreparedEnvironment } from "./environment.ts";
import { Keeper } from "./kept.ts";
import { warnOfFewMappings } from "./mappings.ts";
import { checkNode } from "./node.ts";
import { copyBytes, readCloseOptions, readPoolOptions, readPrepareOptions, readRunOptions } from "./options.ts";
import { Pool } from "./pool.ts";
import { MOST_RUNS_OF_A_PROCESS } from "./schedule.ts";
import type { SharedBytes } from "./shared-bytes.ts";
import { Starter } from "./starter.ts";
import type { CloseOptions, Counts, IsotapeOptions, PrepareOptions, RunOptions, RunResult } from "./types.ts";

/** Starts worker processes, runs programs in them, ends them. A service needs one. */
export class Isotape {
  readonly #pool: Pool;

  constructor(options: IsotapeOptions = {}) {
    checkNode();
    const poolOptions = readPoolOptions(options);
    const { cacheDirectory, maxRuns, maxRunsPerTenant, keepForServiceMiB, shared } = poolOptions;
    const worker = workerBinary();
    const keeper = cacheDirectory === undefined ? undefined : new Keeper(cacheDirectory, worker);
    const runsOfAWorker = Math.min(maxRuns, shared ? maxRuns : maxRunsPerTenant, MOST_RUNS_OF_A_PROCESS);
    this.#pool = new Pool(poolOptions, new Starter(worker, worker, runsOfAWorker, keepForServiceMiB), keeper);
    if (shared) warnOfFewMappings();
  }

  /** Resolves with whatever happens to the program. Rejects with an `IsotapeError` if nothing of it ran. */
  run(options: RunOptions): Promise<RunResult> {
    // Not an async function, which would hand the result on in three more steps.
    try {
      return this.#pool.run(readRunOptions(options));
    } catch (error) {
      return Promise.reject(error);
    }
  }

  /** Runs your own setup code once, in a process of its own, and stores the state it leaves. */
  async prepare(options: PrepareOptions): Promise<PreparedEnvironment> {
    return this.#pool.prepare(readPrepareOptions(options));
  }

  /** Stores a copy of the bytes, which programs then read without one of their own. */
  async shareBytes(bytes: Uint8Array): Promise<SharedBytes> {
    return this.#pool.shareBytes(() => copyBytes(bytes));
  }

  /** How many runs and processes there were so far. Tells whether `maxProcesses` is too small. */
  counts(): Counts {
    return this.#pool.counts;
  }

  /** Takes no more runs, lets accepted ones finish or cancels them, and ends the processes. */
  async close(options: CloseOptions = {}): Promise<void> {
    await this.#pool.close(readCloseOptions(options));
  }

  /** The same as `close()`, for `await using`. */
  [Symbol.asyncDispose](): Promise<void> {
    return this.close();
  }
}

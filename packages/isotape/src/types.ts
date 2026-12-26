/** The public types, word for word as in docs/api.md; test/api.test.ts compares them. */
import type { PreparedEnvironment } from "./environment.ts";

export interface IsotapeOptions {
  /** Which programs may share a worker process. Default 'process-per-tenant'. */
  readonly placement?: 'process-per-tenant' | 'shared-process';
  /** Programs running at once, all tenants together. Others wait. At least 1. Default 32. */
  readonly maxRuns?: number;
  /**
   * Programs of one tenant running at once, with those that have ended for you but do not stop, those whose compiled form
   * is being made, and large ones whose memory is still being given back. Others wait. At least 1. Default 8.
   */
  readonly maxRunsPerTenant?: number;
  /**
   * Worker processes that take programs, busy and idle together. At least 1. Default: one for each 256 MiB of memory, at
   * least 64 and at most 256. Not a bound for all: old ones may still be finishing. All together are at most the larger of
   * `maxProcesses` and `maxRuns + 1`, one more with the spare process, and `maxProcesses` more while setups run.
   */
  readonly maxProcesses?: number;
  /**
   * What isotape keeps ready before there is a run for it. 'auto': with 'process-per-tenant' and `idleProcessMs` above 0, a
   * worker process for the next tenant that has none, beside `maxProcesses`. And in each process an isolate for the next run, with
   * its prepared environment loaded if that is not large, for as long as such runs come. 'everything': also with a large
   * environment, for as long as the process is there, and in the process for the next tenant too. 'nothing': none of it, which
   * takes the least memory. Fixed for as long as the instance lives. Default 'auto'.
   */
  readonly keepReady?: 'nothing' | 'auto' | 'everything';
  /** A worker process with nothing to run ends after this long. 0 ends it at once. Default 30 000. */
  readonly idleProcessMs?: number;
  /** A directory to keep prepared environments in between service starts, for this user only. Default: not kept. */
  readonly cacheDirectory?: string;
  /**
   * On Linux: gives each worker process a memory group with a limit of its own, so that a full machine or container costs a
   * worker process and not your service. Needs a system that lets your service do that: if it cannot be done, programs run as without, and your
   * service hears the warning `ISOTAPE_NO_MEMORY_GROUPS` once. Can end a process that would go on without. Default false.
   */
  readonly memoryGroups?: boolean;
}

export interface RunOptions {
  /** Whose program this is, in at most 1,000 characters. Required. */
  readonly tenant: string;
  /** The program: the source text of an ES module. */
  readonly code: string;
  /** Other modules the program may import: the exact name it imports, in at most 1,000 characters, and the source text. */
  readonly modules?: Readonly<Record<string, string>>;
  /** Given to the program as its first argument. */
  readonly input?: unknown;
  /** Your functions the program may call, by name, each in at most 1,000 characters: its second argument. */
  readonly host?: Readonly<Record<string, HostFunction>>;
  readonly limits?: Limits;
  /** Made by `prepare`. Default: plain JavaScript. */
  readonly environment?: PreparedEnvironment;
  /** Abort it to cancel the run. */
  readonly signal?: AbortSignal;
}

export type RunResult =
  | OkResult
  | ErrorResult
  | LimitResult
  | CancelledResult
  | LostResult;

export interface ResultBase {
  readonly output: Output;
  /** Failures of your own host functions that isotape knew of when the run ended or you cancelled it, the first 16. */
  readonly hostErrors: readonly HostError[];
  /**
   * Host calls that never reached your functions: they still waited for room when the program ended, or came when you had
   * cancelled the run. `undefined` if nobody knows how many: after `'lost'`, and after a `'limit'` or `'cancelled'` whose
   * program did not stop when told, or that V8 had to give up in the middle of one of its functions, such as when the
   * memory is full there.
   */
  readonly callsNotSent: number | undefined;
}

/** The program finished. */
export interface OkResult extends ResultBase {
  readonly status: 'ok';
  readonly value: unknown;
  readonly usage: Usage;
}

/** The program failed by itself: it threw, did not compile, or gave a result that cannot cross. */
export interface ErrorResult extends ResultBase {
  readonly status: 'error';
  readonly error: ProgramError;
  readonly usage: Usage;
}

/** The program was stopped: it reached a limit, or its process held too much memory. */
export interface LimitResult extends ResultBase {
  readonly status: 'limit';
  /** `'process-memory'`: the programs of its process held too much together, of working memory, machine code, memory in all or addresses for it. By itself that says nothing against this one. */
  readonly limit: 'memory' | 'cpu' | 'wall' | 'value' | 'process-memory';
  /** Only with `'process-memory'`: this was the only run in that process since the process started, so it is this program's doing, unless the system allows a process far fewer mappings than usual (`vm.max_map_count`). */
  readonly alone?: boolean;
  /** Only with `'process-memory'`: what is known about it, for your log. Holds no text of a program and no name of a tenant. */
  readonly reason?: string;
  /** Names of your host functions that had not answered when your service was told of the limit. */
  readonly waitingFor: readonly string[];
  readonly usage: Usage;
}

/** You cancelled it: its `signal` was aborted, or `close({ cancelRuns: true })`. */
export interface CancelledResult extends ResultBase {
  readonly status: 'cancelled';
  readonly usage: Usage;
}

/** Its worker process ended under it. What it had done by then is unknown. */
export interface LostResult extends ResultBase {
  readonly status: 'lost';
  /** This was the only run in that process since the process started. */
  readonly alone: boolean;
  /** What is known about the end of the process, for your log. Holds no text of a program. */
  readonly reason: string;
}

export interface Output {
  readonly stdout: string;
  readonly stderr: string;
  /** The program wrote more than `outputBytes`; the rest was dropped. */
  readonly truncated: boolean;
}

/** Plain text taken from what the program threw. */
export interface ProgramError {
  readonly name: string;
  readonly message: string;
  /** With positions in the program. Never a path or a frame of your service. */
  readonly stack: string;
  readonly code?: string | number;
}

export interface HostError {
  /** The name of the function that failed. */
  readonly name: string;
  /** What it threw, as it was. */
  readonly error: unknown;
}

export interface Usage {
  /**
   * From the call of `run` to the start of the program: the queue, the start of a process, and the wait in it. Rarely also up to 5
   * seconds in which the program stood still for the memory of an isolate made ahead: docs/neighbours.md, "For an isolate made ahead".
   */
  readonly waitedMs: number;
  /** From the start of the program to its end, without what `waitedMs` has of that. Compiling its code is part of it. */
  readonly wallMs: number;
  /** Processor time of the program's thread. */
  readonly cpuMs: number;
}

export interface Limits {
  /** JavaScript objects, strings and compiled JavaScript. Default 128. */
  readonly heapMiB?: number;
  /** Bytes in `ArrayBuffer`s, resizable ones too, and WebAssembly memories, which live outside the heap. Default 128. */
  readonly buffersMiB?: number;
  /** Processor time. Default 1 000. */
  readonly cpuMs?: number;
  /** Time from the start of the program, as `wallMs` of `Usage` counts it: whatever it waits for itself is included. Default 10 000. */
  readonly wallMs?: number;
  /** Output kept, `stdout` and `stderr` together. Default 1 048 576. */
  readonly outputBytes?: number;
  /** The largest value that may leave the isolate at once, by the memory it takes in your service. Default 8 388 608. */
  readonly valueBytes?: number;
  /** Host calls in flight at once. Default 64. */
  readonly hostCalls?: number;
}

export type HostFunction = (value: unknown, context: HostContext) => unknown;

export interface HostContext {
  /** Aborted when the run ends, however it ends. Pass it on to what you wait for. */
  readonly signal: AbortSignal;
  /** The `tenant` of the run that calls. It comes from you, not from the program. */
  readonly tenant: string;
}

export interface PrepareOptions {
  /** The source text of an ES module. Your own code only: every program of every tenant starts from what it leaves. */
  readonly trustedCode: string;
  /** Other modules `trustedCode` may import, with names of at most 1,000 characters. Trusted in the same way. */
  readonly modules?: Readonly<Record<string, string>>;
  /** Limits of the setup itself. The same defaults as `run`. */
  readonly limits?: Pick<Limits, 'heapMiB' | 'buffersMiB' | 'cpuMs' | 'wallMs'>;
  /**
   * Whether an isolate with this environment loaded is kept ready for the next run from it: see `keepReady` of `IsotapeOptions`.
   * If that is 'nothing' for the `Isotape`, it is 'nothing' here too. Default: what the `Isotape` has.
   */
  readonly keepReady?: 'nothing' | 'auto' | 'everything';
}

/** Plain numbers since the `Isotape` was made. They only go up. */
export interface Counts {
  /** Runs that were accepted, however they ended. */
  readonly runs: number;
  /** Starts of worker processes for runs, also of the spare ones, and also those that failed. Not those of `prepare`. */
  readonly processesStarted: number;
  /** Idle processes that were ended because a new one needed their place. */
  readonly processesEndedForOthers: number;
}

export interface CloseOptions {
  /** Cancel runs in flight and waiting, instead of letting them finish. Default false. */
  readonly cancelRuns?: boolean;
}

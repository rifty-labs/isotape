import { AsyncLocalStorage } from "node:async_hooks";
import { badOption, ErrorForGuest, IsotapeError } from "./errors.ts";
import { cannotCross, type RunRequest } from "./options.ts";
import type { Place } from "./bytes-file.ts";
import type { Outgoing } from "./outbox.ts";
import type { Text, WorkerProcess } from "./process.ts";
import type { Answer, Call, Ended, Frame, KeepReady, Outcome } from "./protocol/index.ts";
import type { Shared } from "./shared-bytes.ts";
import type { HostContext, HostError, LimitResult, Output, RunResult } from "./types.ts";

const MAX_HOST_ERRORS = 16;

/** An answer that waits here, because the program has not taken those before it. */
interface HeldAnswer {
  readonly frames: Frame[];
  /** What brings the shared bytes in it. */
  readonly after: readonly Outgoing[];
}

/** One of its own for each result: they belong to different callers. */
const noOutput = (): Output => ({ stdout: "", stderr: "", truncated: false });

/**
 * All that a host function and what waits for it hold of a run. A function may go on for long after the end of
 * the run, and must not keep its input and its result until then.
 */
export class Link {
  /** Until it is settled. */
  run: Run | undefined;
  #abort: AbortController | undefined;

  constructor(run: Run) {
    this.run = run;
  }

  /** Most functions do not look at it, and making one costs more than the rest of a call. */
  get signal(): AbortSignal {
    if (this.#abort === undefined) {
      this.#abort = new AbortController();
      if (this.run === undefined) this.#abort.abort();
    }
    return this.#abort.signal;
  }

  cut(): void {
    this.run = undefined;
    const abort = this.#abort;
    // Later, because it runs code of the service, which may call `run` or `close`.
    if (abort !== undefined) queueMicrotask(() => abort.abort());
  }
}

function contextOf(tenant: string, link: Link): HostContext {
  return Object.freeze({
    tenant,
    get signal() {
      return link.signal;
    },
  });
}

export function outputOf({ stdout, stderr, truncated }: Ended): Output {
  return { stdout: stdout.toString(), stderr: stderr.toString(), truncated };
}

/** One call of `run`, from the queue to its result. Settles its promise once. */
export class Run {
  readonly request: RunRequest;
  /** Lower for an earlier call of `run`. */
  readonly order: number;
  readonly result: Promise<RunResult>;
  #resolve!: (result: RunResult) => void;
  #reject!: (error: unknown) => void;
  /** Set when nothing more may come of it: no answer, no error, no second result. */
  settled = false;
  /** Whether the caller has asked for its end. No function is called from then on. */
  unwanted = false;
  /** Whether its process knows of that: later, if the pool was in the middle of a step. */
  cancelled = false;
  /** On the caller's signal. */
  listener: Disposable | undefined;

  /** The process it has a place in. */
  process: WorkerProcess | undefined;
  /** What its process may make ahead for the next one like it. The pool sets it. */
  keepReady: KeepReady = "auto";
  /** What that process keeps about it. */
  id = 0;
  start: Outgoing | undefined;
  /** Those `start` names, until it has gone out. */
  texts: readonly Text[] = [];
  /** Those the input names, and those its host functions have returned. Its process may name them until it leaves. */
  sharedBytes: Set<Shared> | undefined;
  /** Of the file of its process. Those of its input come first. */
  places: Place[] = [];
  /** What its host functions have returned takes so much of them. */
  answersInFile = 0;
  /** Messages after `start` that the pipe has not been given whole. */
  unsent = 0;
  lastAnswer: Outgoing | undefined;
  /** Bytes of answers that were sent and that the program has not taken, as far as the worker has said. */
  untaken = 0;
  /** The part of these that the pipe was given whole. The program cannot have taken more. */
  takeable = 0;
  /** Answers that wait until it has, in their order. */
  heldAnswers: HeldAnswer[] = [];
  /** Host calls that have come and whose functions were not called yet. */
  readonly unstarted: Call[] = [];
  /** Host calls that came when the caller had asked for its end. Their functions are not called. */
  #lateCalls = 0;
  /** How many processes it has been given to. */
  handed = 0;
  /** How many of them were spare ones that never were up. */
  neverUp = 0;
  /** Whether one of them had no room for it. */
  foundNoRoom = false;
  /** The `number` of the last that had none. Not the process itself: this run may go on for long after that is gone. */
  noRoomIn: number | undefined;
  /** Which it is of all that its process was given. */
  nth = 0;
  startedAt = 0;
  /** When it was cancelled or settled. Its process ends it soon after that. */
  stoppedAt = Infinity;
  /** When its process is ended if the run has not. */
  deadline = Infinity;

  readonly #called = performance.now();
  /** Names of the functions called and not answered, by the id of the call. */
  readonly #calls = new Map<number, string>();
  readonly #hostErrors: HostError[] = [];
  /** The caller's `AsyncLocalStorage`: the pipe is read in that of another run, or of none. */
  readonly #inContext: ReturnType<typeof AsyncLocalStorage.snapshot> | undefined;
  readonly link = new Link(this);
  #context: HostContext | undefined;

  constructor(request: RunRequest, order: number) {
    this.request = request;
    this.order = order;
    this.sharedBytes = request.sharedBytes;
    this.result = new Promise((resolve, reject) => {
      this.#resolve = resolve;
      this.#reject = reject;
    });
    if (request.hostFunctions.length > 0) this.#inContext = AsyncLocalStorage.snapshot();
  }

  /** Host calls the worker cannot have an answer to yet. */
  get openCalls(): number {
    return this.#calls.size + this.unsent + this.heldAnswers.length + this.#lateCalls;
  }

  called({ call, fn }: Call): void {
    if (this.cancelled) this.#lateCalls++;
    else this.#calls.set(call, this.request.hostNames[fn]!);
  }

  /** It had come, but the caller asked for the end before its function was called. */
  tooLate({ call }: Call): void {
    this.#calls.delete(call);
    this.#lateCalls++;
  }

  answered(call: number): void {
    this.#calls.delete(call);
  }

  /** Calls the host function. Never throws. */
  invoke({ fn, value }: Call): Promise<unknown> {
    const context = (this.#context ??= contextOf(this.request.tenant, this.link));
    return new Promise((resolve) => resolve(this.#inContext!(this.request.hostFunctions[fn]!, value, context)));
  }

  /** What the program gets for what the function threw. */
  failed(fn: number, error: unknown): Answer {
    try {
      if (error instanceof ErrorForGuest) {
        const { message, code } = error;
        const hasCode = typeof code === "string" || typeof code === "number";
        if (typeof message === "string") return { type: "error", message, code: hasCode ? code : undefined };
      }
    } catch {
      // A getter of it threw. Nobody would catch that, and it would end the service.
    }
    this.#note(this.request.hostNames[fn]!, error);
    return { type: "failed" };
  }

  /** The function gave back what cannot be sent. */
  answerCannotCross(fn: number, error: unknown): void {
    const name = this.request.hostNames[fn]!;
    this.#note(name, cannotCross(`What the host function ${JSON.stringify(name)} returned cannot be sent to the program.`, error));
  }

  #note(name: string, error: unknown): void {
    // The result has the list already, and belongs to the caller. And a function may well fail because its run was cancelled.
    if (this.settled || this.unwanted || this.#hostErrors.length === MAX_HOST_ERRORS) return;
    this.#hostErrors.push({ name, error });
  }

  /** The worker's last word about it. `alone`: no other run was ever in that process. */
  end(ended: Ended, alone: boolean): void {
    const { outcome, wallMs, cpuMs } = ended;
    const { limits } = this.request;
    // Each result names them again: for fields that are spread into an object V8 allocates again after every three.
    const hostErrors = this.#hostErrors;
    const callsNotSent = ended.callsNotSent === undefined ? undefined : ended.callsNotSent + this.#lateCalls;
    const output = outputOf(ended);
    const usage = { waitedMs: this.startedAt - this.#called + ended.waitedMs, wallMs, cpuMs };
    switch (outcome.type) {
      case "ok":
        return this.#settle({ status: "ok", value: outcome.value, hostErrors, callsNotSent, output, usage });
      case "error":
        return this.#settle({ status: "error", error: outcome.error, hostErrors, callsNotSent, output, usage });
      case "limit":
        return this.#settle({
          status: "limit",
          ...limitOf(outcome.limit, alone),
          waitingFor: [...new Set(this.#calls.values())],
          hostErrors,
          callsNotSent,
          output,
          usage,
        });
      case "cancelled":
        return this.#settle({ status: "cancelled", hostErrors, callsNotSent, output, usage });
      case "input-too-large":
        return this.reject(
          new IsotapeError(
            "ISOTAPE_INPUT_TOO_LARGE",
            `The input does not fit into the program's memory: \`limits.heapMiB\` is ${limits.heapMiB}, ` +
              `\`limits.buffersMiB\` is ${limits.buffersMiB}. Raise the one it needs. ` +
              "If that does not help, it reached a bound that is fixed: split large arrays and objects, and join small `Uint8Array`s. " +
              "If the same input has fitted before with the same limits, the process may have had no large piece of its heaps left just then: call again.",
          ),
        );
      case "limits-too-small":
        return this.reject(
          badOption(
            `\`limits.heapMiB\` is ${limits.heapMiB} and \`limits.buffersMiB\` is ${limits.buffersMiB}. ` +
              `This environment needs at least ${outcome.heapMiB} and ${outcome.buffersMiB}.`,
          ),
        );
      default:
        throw new Error(`A run does not end with "${outcome.type}"`);
    }
  }

  /** It was cancelled and nothing of it ran. */
  endUnstarted(): void {
    this.#settle({
      status: "cancelled",
      output: noOutput(),
      hostErrors: this.#hostErrors,
      callsNotSent: 0,
      usage: { waitedMs: performance.now() - this.#called, wallMs: 0, cpuMs: 0 },
    });
  }

  lose(alone: boolean, reason: string): void {
    const hostErrors = this.#hostErrors;
    this.#settle({ status: "lost", alone, reason, output: noOutput(), hostErrors, callsNotSent: undefined });
  }

  #settle(result: RunResult): void {
    if (this.settled) return;
    this.#close();
    this.#resolve(result);
  }

  /** Nothing of the program ran. */
  reject(error: unknown): void {
    if (this.settled) return;
    this.#close();
    this.#reject(error);
  }

  /** Stops listening to the caller's signal. */
  unlisten(): void {
    try {
      this.listener?.[Symbol.dispose]();
    } catch {
      // `removeEventListener` may be the caller's own. That it fails changes nothing about how the run ends.
    }
  }

  #close(): void {
    this.settled = true;
    this.heldAnswers = [];
    this.stoppedAt = Math.min(this.stoppedAt, performance.now());
    this.unlisten();
    this.link.cut();
  }
}

/** As the service is to see it. */
function limitOf(limit: Extract<Outcome, { readonly type: "limit" }>["limit"], alone: boolean): Pick<LimitResult, "limit" | "alone" | "reason"> {
  if (limit !== "process-memory" && limit !== "process-memory-of-all") return { limit };
  let reason = "The programs of its worker process held too much together, of working memory, of machine code, of memory in all or of addresses for it, and this one was chosen to stop.";
  if (alone) reason = "Its worker process held too much working memory, machine code, memory in all or addresses for it, and no other program was ever in that process.";
  else if (limit === "process-memory-of-all") {
    reason =
      "The programs of its worker process, which tenants share, held too much memory or addresses for it together, and nobody can say whose doing it was. " +
      "So all were stopped, and it may not have been this one. For a while the runs of each of these tenants get processes of " +
      "their own. A run that has its process to itself, or a tenant with the default placement, is never stopped for this because of another tenant.";
  }
  return { limit: "process-memory", alone, reason };
}

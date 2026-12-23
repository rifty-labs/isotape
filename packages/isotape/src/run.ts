import { AsyncLocalStorage } from "node:async_hooks";
import { badOption, ErrorForGuest, IsotapeError } from "./errors.ts";
import { cannotCross, type RunRequest } from "./options.ts";
import type { Outgoing } from "./outbox.ts";
import type { WorkerProcess } from "./process.ts";
import type { Answer, Call, Ended } from "./protocol/index.ts";
import type { HostContext, HostError, Output, RunResult } from "./types.ts";

const MAX_HOST_ERRORS = 16;
const noOutput: Output = { stdout: "", stderr: "", truncated: false };

/** One call of `run`, from the queue to its result. Settles its promise once. */
export class Run {
  readonly request: RunRequest;
  /** Lower for an earlier call of `run`. */
  readonly order: number;
  readonly result: Promise<RunResult>;
  #resolve!: (result: RunResult) => void;
  #reject!: (error: IsotapeError) => void;
  /** Set when nothing more may come of it: no answer, no error, no second result. */
  settled = false;
  /** Whether the caller has asked for its end. */
  cancelled = false;
  /** Stops listening to the caller's signal. */
  listener: Disposable | undefined;

  /** The process it has a place in. */
  process: WorkerProcess | undefined;
  /** What that process keeps about it. */
  id = 0;
  start: Outgoing | undefined;
  /** Messages after `start` that the pipe has not been given whole. */
  unsent = 0;
  lastAnswer: Outgoing | undefined;
  /** How many processes it has been given to. */
  handed = 0;
  startedAt = 0;
  /** When its process is ended if the run has not. */
  deadline = Infinity;

  readonly #called = performance.now();
  /** Names of the functions called and not answered, by the id of the call. */
  readonly #calls = new Map<number, string>();
  readonly #hostErrors: HostError[] = [];
  /** The caller's `AsyncLocalStorage`: the pipe is read in that of another run, or of none. */
  readonly #inContext: ReturnType<typeof AsyncLocalStorage.snapshot> | undefined;
  #context: HostContext | undefined;
  #abort: AbortController | undefined;

  constructor(request: RunRequest, order: number) {
    this.request = request;
    this.order = order;
    this.result = new Promise((resolve, reject) => {
      this.#resolve = resolve;
      this.#reject = reject;
    });
    if (request.hostFunctions.length > 0) this.#inContext = AsyncLocalStorage.snapshot();
  }

  /** Host calls the worker cannot have an answer to yet. */
  get openCalls(): number {
    return this.#calls.size + this.unsent;
  }

  called({ call, fn }: Call): void {
    this.#calls.set(call, this.request.hostNames[fn]!);
  }

  answered(call: number): void {
    this.#calls.delete(call);
  }

  /** Calls the host function. Never throws. */
  async answer({ fn, value }: Call): Promise<Answer> {
    this.#context ??= this.#makeContext();
    try {
      return { type: "value", value: await this.#inContext!(this.request.hostFunctions[fn]!, value, this.#context) };
    } catch (error) {
      return this.#failed(this.request.hostNames[fn]!, error);
    }
  }

  #makeContext(): HostContext {
    // Most functions do not look at the signal, and making one costs more than the rest of a call.
    const signal = () => this.#signal();
    return Object.freeze({
      tenant: this.request.tenant,
      get signal() {
        return signal();
      },
    });
  }

  #signal(): AbortSignal {
    if (this.#abort === undefined) {
      this.#abort = new AbortController();
      if (this.settled) this.#abort.abort();
    }
    return this.#abort.signal;
  }

  #failed(name: string, error: unknown): Answer {
    if (error instanceof ErrorForGuest) {
      const { message, code } = error;
      const hasCode = typeof code === "string" || typeof code === "number";
      if (typeof message === "string") return { type: "error", message, code: hasCode ? code : undefined };
    }
    this.#note(name, error);
    return { type: "failed" };
  }

  /** The function gave back what cannot be sent. */
  answerCannotCross({ fn }: Call, error: unknown): void {
    const name = this.request.hostNames[fn]!;
    this.#note(name, cannotCross(`What the host function ${JSON.stringify(name)} returned cannot be sent to the program.`, error));
  }

  #note(name: string, error: unknown): void {
    // The result has the list already, and belongs to the caller.
    if (this.settled || this.#hostErrors.length === MAX_HOST_ERRORS) return;
    this.#hostErrors.push({ name, error });
  }

  /** The worker's last word about it. */
  end(ended: Ended): void {
    const { outcome } = ended;
    const { limits } = this.request;
    const base = {
      hostErrors: this.#hostErrors,
      output: {
        stdout: ended.stdout.toString(),
        stderr: ended.stderr.toString(),
        truncated: ended.truncated,
      },
      usage: { waitedMs: this.startedAt - this.#called, wallMs: ended.wallMs, cpuMs: ended.cpuMs },
    };
    switch (outcome.type) {
      case "ok":
        return this.#settle({ status: "ok", value: outcome.value, ...base });
      case "error":
        return this.#settle({ status: "error", error: outcome.error, ...base });
      case "limit":
        return this.#settle({
          status: "limit",
          limit: outcome.limit,
          waitingFor: [...new Set(this.#calls.values())],
          ...base,
        });
      case "cancelled":
        return this.#settle({ status: "cancelled", ...base });
      case "input-too-large":
        return this.reject(
          new IsotapeError(
            "ISOTAPE_INPUT_TOO_LARGE",
            `The input does not fit into the program's memory: \`limits.heapMiB\` is ${limits.heapMiB}, ` +
              `\`limits.buffersMiB\` is ${limits.buffersMiB}. Raise the one it needs.`,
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
      output: noOutput,
      hostErrors: this.#hostErrors,
      usage: { waitedMs: performance.now() - this.#called, wallMs: 0, cpuMs: 0 },
    });
  }

  lose(alone: boolean, reason: string): void {
    this.#settle({ status: "lost", alone, reason, output: noOutput, hostErrors: this.#hostErrors });
  }

  #settle(result: RunResult): void {
    if (this.settled) return;
    this.#close();
    this.#resolve(result);
  }

  /** Nothing of the program ran. */
  reject(error: IsotapeError): void {
    if (this.settled) return;
    this.#close();
    this.#reject(error);
  }

  #close(): void {
    this.settled = true;
    this.listener?.[Symbol.dispose]();
    const abort = this.#abort;
    // Later, because it runs code of the service, which may call `run` or `close`.
    if (abort !== undefined) queueMicrotask(() => abort.abort());
  }
}

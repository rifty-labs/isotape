import { Child, type ChildOwner, type WorkMessage } from "./child.ts";
import { NOTE_KEPT } from "./end.ts";
import { IsotapeError } from "./errors.ts";
import { cannotCross } from "./options.ts";
import type { Outgoing } from "./outbox.ts";
import { LATE_MS, SEND_MS } from "./process.ts";
import type { Ended, Prepare, ProgramError } from "./protocol/index.ts";
import { outputOf } from "./run.ts";
import type { Starter } from "./starter.ts";
import type { Output } from "./types.ts";

/** For what V8 does after the code has ended: to store the state, load it, and start from it. */
const STORE_MS = 120_000;

/** What a setup gave. */
export interface Prepared {
  readonly bytes: Uint8Array;
  readonly output: Output;
}

/**
 * One call of `prepare`, in a process that it has for itself and that ends with it. No program ever runs
 * there, because every program would start from what it could change.
 */
export class Setup implements ChildOwner {
  readonly result: Promise<Prepared>;
  #resolve!: (prepared: Prepared) => void;
  #reject!: (error: unknown) => void;

  readonly #starter: Starter;
  readonly #request: Prepare;
  readonly #onGone: () => void;
  /** Undefined while it waits. */
  #child: Child | undefined;
  #message: Outgoing | undefined;
  /** When its process is ended if the setup has not. */
  deadline = Infinity;

  /** Waits for `start`. `onGone` is called when it has no process any more, or will have none; `result` is settled then. */
  constructor(starter: Starter, request: Prepare, onGone: () => void) {
    this.#starter = starter;
    this.#request = request;
    this.#onGone = onGone;
    this.result = new Promise((resolve, reject) => {
      this.#resolve = resolve;
      this.#reject = reject;
    });
  }

  start(): void {
    // No program wrote its last line, and all of it helps.
    const child = (this.#child = new Child(this.#starter, "one", this, NOTE_KEPT));
    try {
      this.#message = child.outbox.send(child.session.prepare(this.#request).frames, []);
    } catch (error) {
      // Such as a message that is too large. No process was started for it.
      return this.fail(cannotCross("The setup cannot be sent to a worker process.", error));
    }
    child.launch();
  }

  get isStarted(): boolean {
    return this.#child !== undefined;
  }

  /** Ends it, whatever it is doing. */
  cancel(): void {
    this.fail(cancelled());
  }

  /** Ends it for this reason. */
  fail(error: unknown): void {
    this.#reject(error);
    if (this.#child === undefined) this.#onGone();
    else this.#child.end();
  }

  /** Ends it if it is late. Called from time to time. */
  check(now: number): void {
    this.#child?.check(now, now > this.deadline ? "The setup did not stop." : undefined);
  }

  ready(): void {
    this.deadline = performance.now() + SEND_MS + this.#request.limits.wallMs + LATE_MS + STORE_MS;
  }

  message(message: WorkMessage): void {
    // `leaving` comes before or after the end of a setup that did not stop when told, and changes nothing here.
    if (message.type !== "ended") return;
    if (this.#message?.sent !== true) throw new Error("It has not been given the setup yet");
    const { outcome } = message;
    const output = outputOf(message);
    if (outcome.type === "environment") this.#resolve({ bytes: outcome.state, output });
    else {
      const [text, cause] = this.#failure(outcome);
      this.#reject(new IsotapeError("ISOTAPE_SETUP_FAILED", text, cause === undefined ? { output } : { cause, output }));
    }
    this.#child!.end();
  }

  /** It is given no values. */
  sharedBytesId(): undefined {}

  ending(): void {}

  gone(reason: string): void {
    const child = this.#child!;
    const text =
      `The process of the setup ended before the state was stored. ${reason}${this.#hint(reason)}` +
      " What the setup printed is lost.";
    // Nothing happens here if it has settled.
    this.#reject(child.began ? new IsotapeError("ISOTAPE_SETUP_FAILED", text) : child.refusal(reason));
    this.#onGone();
  }

  /** V8 can also crash over what it cannot keep, and says nothing then. */
  #hint(reason: string): string {
    const start = "The worker process ended with signal";
    if (!reason.startsWith(start) || reason.startsWith(`${start} SIGKILL`) || reason.includes("Its last line")) return "";
    return " V8 may have failed over something the setup left. Leave out parts of the setup to find it.";
  }

  /** The message, and the cause if there is one. */
  #failure(outcome: Ended["outcome"]): [message: string, cause?: ProgramError] {
    const { heapMiB, buffersMiB, cpuMs, wallMs } = this.#request.limits;
    switch (outcome.type) {
      case "cannot-be-kept":
        return [outcome.message];
      case "error": {
        const { error } = outcome;
        return [`The setup failed: ${title(error)}`, error];
      }
      case "limit":
        switch (outcome.limit) {
          case "memory":
            return [
              `The setup reached a memory limit: \`limits.heapMiB\` is ${heapMiB}, \`limits.buffersMiB\` is ${buffersMiB}. ` +
                "Raise the one it needs. If that does not help, it reached a bound that is fixed, such as the 256 MiB " +
                "V8 may use to work: let the setup do less at once.",
            ];
          case "process-memory":
            return [
              "The process of the setup held too much memory as a whole, and none of its `limits` is the reason. " +
                "Let the setup do less at once.",
            ];
          case "cpu":
            return [`The setup reached \`limits.cpuMs\`, which is ${cpuMs}. Raise it, or let the setup do less.`];
          default:
            return [`The setup reached \`limits.wallMs\`, which is ${wallMs}. Raise it, or let the setup do less.`];
        }
      default:
        throw new Error(`A setup does not end with "${outcome.type}"`);
    }
  }
}

/** Why a setup ended that `close` has cancelled. */
export function cancelled(): IsotapeError {
  return new IsotapeError("ISOTAPE_CLOSED", "This Isotape was closed, and with it the setup.");
}

function title({ name, message }: ProgramError): string {
  return [name, message].filter((text) => text !== "").join(": ");
}

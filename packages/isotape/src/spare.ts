import { Child, type ChildOwner, type WorkMessage } from "./child.ts";
import { ProtocolError } from "./protocol/index.ts";

/**
 * A worker process that stands ready and belongs to nobody. No code of any guest has run in it, and it has been sent
 * nothing but the greeting. It is given away once, and nothing brings it back: who has it is its owner from then on.
 */
export class Spare implements ChildOwner {
  readonly #child: Child;
  readonly #onGone: (hasFailed: boolean) => void;
  #given = false;
  /** It was told to end because nobody needs it. */
  #retired = false;
  #ending = false;

  /** `onGone` is called when it has ended, unless it was given away: `hasFailed` if nobody asked for that. */
  constructor(binary: string, onGone: (hasFailed: boolean) => void) {
    this.#onGone = onGone;
    this.#child = new Child(binary, "later", this);
  }

  launch(): void {
    this.#child.launch();
    // Nobody waits for it, so the service may end.
    this.#child.keepsService(false);
  }

  /** Whether it can be given away. It need not be up yet: that is sooner than one started now. */
  get isFree(): boolean {
    return !this.#given && !this.#ending;
  }

  /** From now on it is this owner's alone. */
  giveTo(owner: ChildOwner): Child {
    if (!this.isFree) throw new Error("The spare process is not there to be given away");
    this.#given = true;
    this.#child.handTo(owner);
    this.#child.keepsService(true);
    return this.#child;
  }

  /** Ends it, because nobody needs it. */
  retire(): void {
    if (!this.isFree) return;
    this.#retired = true;
    this.#child.end();
  }

  /** Ends it if it is late. Called from time to time. */
  check(now: number): void {
    this.#child.check(now, undefined);
  }

  /** For the tests: test/holds.ts has what must be true of it after every step. */
  get state() {
    return { child: this.#child, wasGiven: this.#given };
  }

  ready(): void {}

  message(message: WorkMessage): void {
    if (message.type !== "leaving") throw new ProtocolError("unknown-run");
    this.#child.end();
  }

  /** It is given no values. */
  sharedBytesId(): undefined {}

  ending(): void {
    this.#ending = true;
  }

  gone(): void {
    this.#onGone(!this.#retired);
  }
}

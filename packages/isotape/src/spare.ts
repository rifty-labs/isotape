import { Child, type ChildOwner } from "./child.ts";
import type { Starter } from "./starter.ts";

/**
 * A worker process that stands ready and belongs to nobody. No code of any guest has run in it, and it has been sent
 * nothing but the greeting. It is given away once, and nothing brings it back: who has it is its owner from then on.
 */
export class Spare implements ChildOwner {
  readonly #child: Child;
  readonly #onGone: (broke: boolean) => void;
  #given = false;
  #ending = false;
  #retired = false;

  /** `onGone` is called when it has ended, unless it was given away. `broke` if nobody asked for that. */
  constructor(starter: Starter, onGone: (broke: boolean) => void) {
    this.#onGone = onGone;
    this.#child = new Child(starter, "later", this);
  }

  launch(): void {
    this.#child.launch();
    // Nobody waits for it, so the service may end.
    this.#child.keepsService(false);
  }

  /**
   * Whether it can be given away. It need not be up yet: its start has a lead over one that begins now. If it never is up,
   * the runs it was given get another process.
   */
  get isFree(): boolean {
    return !this.#given && !this.#ending;
  }

  get isLaunched(): boolean {
    return this.#child.isLaunched;
  }

  /** Whether it is up. */
  get isReady(): boolean {
    return this.#child.isReady;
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

  /** That can only be `leaving` or `worn-out`: the session refuses all that is about a run. */
  message(): void {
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

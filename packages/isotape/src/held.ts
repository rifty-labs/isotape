import { IsotapeError } from "./errors.ts";
import type { ObjectIds } from "./process.ts";
import type { Frame, Session } from "./protocol/index.ts";

/** The pool something belongs to, and the only one whose processes may get it. */
export interface HeldOwner {
  readonly ids: ObjectIds;
  /** It takes no more runs, or one less needs it. To call `letGo` when nothing is in the middle of a step. */
  released(held: Held): void;
}

/** A process that has something of it. */
export interface Holder {
  /** It is to be forgotten there. No message that names it is on its way. */
  release(held: Held): void;
}

/**
 * Bytes that go to a process once, before the first run there that needs them, and stay until the service releases
 * them and no run needs them any more.
 */
export abstract class Held {
  readonly id: number;
  /** Processes that have it. */
  readonly holders = new Set<Holder>();
  readonly #owner: HeldOwner;
  #bytes: Uint8Array | undefined;
  /** Runs accepted with it, or given it by a host function, that may still name it to their process. */
  #users = 0;
  #released = false;

  /** Nobody may change `bytes` from now on. */
  constructor(bytes: Uint8Array, owner: HeldOwner) {
    this.id = owner.ids.take();
    this.#bytes = bytes;
    this.#owner = owner;
  }

  /** Why another Isotape refuses it, and why nobody gets it any more. */
  protected abstract refusal(why: "foreign" | "released"): IsotapeError;

  /** The message that brings it to a process. */
  abstract bring(session: Session): Frame[];

  get bytes(): Uint8Array {
    if (this.#bytes === undefined) throw new Error("The state is gone, or the shared bytes are, and a run still wants it");
    return this.#bytes;
  }

  /** Throws if a run of `owner` may not begin with it now. */
  check(owner: HeldOwner): void {
    if (this.#owner !== owner) throw this.refusal("foreign");
    if (this.#released) throw this.refusal("released");
  }

  get isReleased(): boolean {
    return this.#released;
  }

  use(): void {
    this.#users++;
  }

  unuse(): void {
    this.#users--;
    if (this.#released) this.#owner.released(this);
  }

  /** From now on `check` refuses it. */
  release(): void {
    if (this.#released) return;
    this.#released = true;
    this.#owner.released(this);
  }

  /** Forgets it, here and in all processes, if it is released and no run needs it. */
  letGo(): void {
    if (!this.#released || this.#users > 0 || this.#bytes === undefined) return;
    this.#bytes = undefined;
    for (const process of this.holders) process.release(this);
    this.holders.clear();
    this.#owner.ids.free(this.id);
  }

  /** For the tests: test/holds.ts has what must be true of it after every step. */
  get state() {
    return { users: this.#users, isReleased: this.#released, isHeld: this.#bytes !== undefined };
  }
}

import { badOption, IsotapeError } from "./errors.ts";
import type { ObjectIds, WorkerProcess } from "./process.ts";
import type { Output } from "./types.ts";

/** The pool a state belongs to, and the only one whose processes may get it. */
export interface StateOwner {
  readonly ids: ObjectIds;
  /** It takes no more runs. To call `letGo` when nothing is in the middle of a step. */
  released(state: State): void;
}

/** What a setup left, as V8 stored it. Its bytes go from the setup's process to workers, and nowhere else. */
export class State {
  readonly id: number;
  /** Processes that have it. */
  readonly holders = new Set<WorkerProcess>();
  readonly #owner: StateOwner;
  #bytes: Uint8Array | undefined;
  /** Runs accepted with it and not settled. */
  #users = 0;
  #released = false;

  constructor(id: number, bytes: Uint8Array, owner: StateOwner) {
    this.id = id;
    this.#bytes = bytes;
    this.#owner = owner;
  }

  get bytes(): Uint8Array {
    if (this.#bytes === undefined) throw new Error("The state is gone, and a run still wants it");
    return this.#bytes;
  }

  /** Throws if a run of `owner` may not begin with it now. */
  check(owner: StateOwner): void {
    if (this.#owner !== owner) {
      throw badOption("`environment` was made by another Isotape. Prepare it with the one that runs the program.");
    }
    if (this.#released) {
      throw new IsotapeError(
        "ISOTAPE_RELEASED",
        "`environment` was released before this call. Release it after the last call that needs it, or prepare it again.",
      );
    }
  }

  use(): void {
    this.#users++;
  }

  unuse(): void {
    this.#users--;
    this.letGo();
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

/** For the constructor, which takes nothing: a caller could reach it. */
let making: { readonly state: State; readonly output: Output } | undefined;
/** The state of an environment. Undefined for anything else, whatever it looks like. */
export let stateOf: (value: unknown) => State | undefined;

/** Not a method of the class: the service must have no way to make one from bytes of its own. */
export function makeEnvironment(state: State, output: Output): PreparedEnvironment {
  making = { state, output };
  return Reflect.construct(PreparedEnvironment, []);
}

/** Only `prepare` makes one. It cannot be made from bytes or read as bytes. */
export class PreparedEnvironment {
  readonly #state: State;
  /** What the setup code printed. */
  readonly output: Output;

  static {
    stateOf = (value) => (typeof value === "object" && value !== null && #state in value ? value.#state : undefined);
  }

  private constructor() {
    if (making === undefined) throw new TypeError("Only `prepare` makes a PreparedEnvironment.");
    const { state, output } = making;
    making = undefined;
    this.#state = state;
    this.output = output;
  }

  /** Free its memory. Runs already called keep it, waiting ones too; later ones reject `ISOTAPE_RELEASED`. */
  release(): void {
    this.#state.release();
  }
}

import { badOption, IsotapeError } from "./errors.ts";
import { Held } from "./held.ts";
import type { Frame, Session } from "./protocol/index.ts";
import type { Output } from "./types.ts";

/** What a setup left, as V8 stored it. Its bytes go from the setup's process to workers and into `cacheDirectory`, and nowhere else. */
export class State extends Held {
  protected refusal(why: "foreign" | "released"): IsotapeError {
    if (why === "foreign") {
      return badOption("`environment` was made by another Isotape. Prepare it with the one that runs the program.");
    }
    return new IsotapeError(
      "ISOTAPE_RELEASED",
      "`environment` was released before this call. Release it after the last call that needs it, or prepare it again.",
    );
  }

  bring(session: Session): Frame[] {
    return session.loadEnvironment(this.id, this.bytes);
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

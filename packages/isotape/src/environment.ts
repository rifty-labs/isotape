import { badOption, IsotapeError } from "./errors.ts";
import { Held, type HeldOwner } from "./held.ts";
import type { Frame, Session } from "./protocol/index.ts";
import type { Output } from "./types.ts";

const MIB = 1024 * 1024;
/** The numbers of ours that stand before V8's bytes: `HEAD` in crates/isotape-core/src/snapshot.rs. */
const HEAD_BYTES = 48;
/** The worker takes no state that says it wastes more: `MOST_WASTED` in crates/isotape-core/src/heap.rs. */
const MOST_WASTED_MIB = 504 + 128;

/** What a setup left, as V8 stored it. Its bytes go from the setup's process to workers and into `cacheDirectory`, and nowhere else. */
export class State extends Held {
  /**
   * What each run that starts from it takes of the heap of its process beyond its limits: V8 gives out the heap in steps, and
   * large objects leave a part of theirs unused. The worker reads the same from the same bytes.
   */
  readonly wastedMiB: number;

  constructor(bytes: Uint8Array, owner: HeldOwner) {
    // It comes with what the setup printed, or from a file, and would keep all of that for as long as it lives. A
    // small rest is not worth the copy.
    const { byteLength } = bytes.buffer;
    super(byteLength - bytes.length > bytes.length / 8 ? new Uint8Array(bytes) : bytes, owner);
    this.wastedMiB = wastedBy(bytes);
  }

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

/** In whole MiB, never too little. Numbers that cannot be true must not make a run wait for ever, so there is a most. */
function wastedBy(bytes: Uint8Array): number {
  // The worker refuses it.
  if (bytes.length < HEAD_BYTES) return 0;
  const head = new DataView(bytes.buffer, bytes.byteOffset, HEAD_BYTES);
  const [held, addresses] = [head.getBigUint64(32, true), head.getBigUint64(40, true)];
  return Math.min(Math.max(0, Math.ceil(Number(addresses - held) / MIB)), MOST_WASTED_MIB);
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

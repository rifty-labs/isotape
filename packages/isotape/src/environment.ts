import { badOption, IsotapeError } from "./errors.ts";
import { Held, type HeldOwner } from "./held.ts";
import type { Frame, KeepReady, Session } from "./protocol/index.ts";
import type { Output } from "./types.ts";

const MIB = 1024 * 1024;
/** Up to the last number that is read here. More of ours stands behind it: `HEAD` in crates/isotape-core/src/snapshot.rs. */
const READ_BYTES = 48;
/** The worker takes no state that says it wastes more: `MOST_WASTED` in crates/isotape-core/src/heap.rs. */
const MOST_WASTED_MIB = 504 + 128;
/**
 * No worker loads a state ahead that takes more of the heaps: `MOST_AHEAD` in crates/isotape-core/src/heap.rs. All heaps of a
 * process have 3968 MiB: the runs in it 3584 of them, the isolate 8 of its own, and V8 up to 16.
 */
const MOST_KEPT_READY_MIB = 360;

/** What a setup left, as V8 stored it. Its bytes go from the setup's process to workers and into `cacheDirectory`, and nowhere else. */
export class State extends Held {
  /**
   * What each run that starts from it takes of the heap of its process beyond its limits: V8 gives out the heap in steps, and
   * large objects leave a part of theirs unused. The worker reads the same from the same bytes.
   */
  readonly wastedMiB: number;
  /** What it takes of the heaps of a process once it is loaded. */
  readonly #loadedMiB: number;
  /** What is kept ready for the runs that start from it. */
  readonly keepReady: KeepReady;

  constructor(bytes: Uint8Array, owner: HeldOwner, keepReady: KeepReady = "auto") {
    // It comes with what the setup printed, or from a file, and would keep all of that for as long as it lives. A
    // small rest is not worth the copy.
    const { byteLength } = bytes.buffer;
    super(byteLength - bytes.length > bytes.length / 8 ? new Uint8Array(bytes) : bytes, owner);
    const { held, addresses } = headOf(bytes);
    // Numbers that cannot be true must not make a run wait for ever, so there is a most.
    this.wastedMiB = Math.min(Math.max(0, inMiB(addresses - held)), MOST_WASTED_MIB);
    this.#loadedMiB = inMiB(addresses);
    this.keepReady = keepReady;
  }

  /** Whether the process that stands ready for the next tenant may load it. */
  get isForNewTenants(): boolean {
    return this.keepReady === "everything" && this.#loadedMiB <= MOST_KEPT_READY_MIB;
  }

  /** The service has asked for something that it will not get, and nothing else would tell. */
  warnIfTooLarge(): void {
    if (this.keepReady !== "everything" || this.isForNewTenants) return;
    process.emitWarning(
      `isotape: a prepared environment is too large to be kept ready, so each run loads it. It takes ${this.#loadedMiB} MiB ` +
        `of the memory for heaps, and at most ${MOST_KEPT_READY_MIB} MiB fit beside the runs of a process. ` +
        "Leave less in it, or give `prepare` another `keepReady`.",
      { code: "ISOTAPE_NOT_KEPT_READY" },
    );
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

/** What its objects take, and how many addresses that is. */
function headOf(bytes: Uint8Array): { readonly held: number; readonly addresses: number } {
  // The worker refuses it.
  if (bytes.length < READ_BYTES) return { held: 0, addresses: 0 };
  const head = new DataView(bytes.buffer, bytes.byteOffset, READ_BYTES);
  return { held: Number(head.getBigUint64(32, true)), addresses: Number(head.getBigUint64(40, true)) };
}

/** Whole ones, never too few. */
function inMiB(bytes: number): number {
  return Math.ceil(bytes / MIB);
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

import { badOption, IsotapeError } from "./errors.ts";
import { Held } from "./held.ts";
import type { Frame, Session } from "./protocol/index.ts";
import { byteLength } from "./protocol/wire.ts";

/** The larger of the pages of the systems isotape runs on: macOS on arm64 has these, Linux on x64 has 4 KiB. */
const PAGE_BYTES = 16 * 1024;

/** The service's own copy of shared bytes. Each process that needs them gets one more. */
export class Shared extends Held {
  /** What a run that writes everywhere takes beyond its limits. */
  get mostCopied(): number {
    return Math.ceil(byteLength(this.bytes) / PAGE_BYTES) * PAGE_BYTES;
  }

  protected refusal(why: "foreign" | "released"): IsotapeError {
    if (why === "foreign") {
      return badOption("These shared bytes were made by another Isotape. Share them with the one that runs the program.");
    }
    return new IsotapeError(
      "ISOTAPE_RELEASED",
      "These shared bytes were released before. Release them after the last call that needs them, or share them again.",
    );
  }

  bring(session: Session): Frame[] {
    return session.shareBytes(this.id, this.bytes);
  }
}

/** For the constructor, which takes nothing: a caller could reach it. */
let making: Shared | undefined;
/** The bytes behind a handle. Undefined for anything else, whatever it looks like. */
export let sharedOf: (value: object) => Shared | undefined;

export function makeSharedBytes(shared: Shared): SharedBytes {
  making = shared;
  return Reflect.construct(SharedBytes, []);
}

/** Only `shareBytes` makes one. */
export class SharedBytes {
  readonly #shared: Shared;
  readonly byteLength: number;

  static {
    sharedOf = (value) => (#shared in value ? value.#shared : undefined);
  }

  private constructor() {
    if (making === undefined) throw new TypeError("Only `shareBytes` makes SharedBytes.");
    this.#shared = making;
    making = undefined;
    this.byteLength = byteLength(this.#shared.bytes);
  }

  /** Free the bytes. Runs already called with them keep them, waiting ones too; later ones reject `ISOTAPE_RELEASED`. */
  release(): void {
    this.#shared.release();
  }
}

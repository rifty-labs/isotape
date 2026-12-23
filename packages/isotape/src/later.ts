/** What `prepare` and `shareBytes` will give. Neither works yet, so nothing makes one of these. */
import type { Output } from "./types.ts";

/** Only `prepare` makes one. It cannot be made from bytes or read as bytes. */
export class PreparedEnvironment {
  readonly #private = true;
  /** What the setup code printed. */
  declare readonly output: Output;

  private constructor() {
    throw new TypeError("Only `prepare` makes a PreparedEnvironment.");
  }

  /** Free its memory. Runs already called keep it, waiting ones too; later ones reject `ISOTAPE_RELEASED`. */
  release(): void {
    void this.#private;
  }
}

/** Only `shareBytes` makes one. */
export class SharedBytes {
  readonly #private = true;
  declare readonly byteLength: number;

  private constructor() {
    throw new TypeError("Only `shareBytes` makes SharedBytes.");
  }

  /** Free the bytes. Runs already called with them keep them, waiting ones too; later ones reject `ISOTAPE_RELEASED`. */
  release(): void {
    void this.#private;
  }
}

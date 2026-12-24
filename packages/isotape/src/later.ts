/** What `shareBytes` will give. It does not work yet, so nothing makes one of these. */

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

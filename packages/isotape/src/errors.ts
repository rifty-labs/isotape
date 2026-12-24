import type { Output } from "./types.ts";

export type IsotapeErrorCode =
  | 'ISOTAPE_BAD_OPTION'
  | 'ISOTAPE_VALUE_CANNOT_CROSS'
  | 'ISOTAPE_INPUT_TOO_LARGE'
  | 'ISOTAPE_SETUP_FAILED'
  | 'ISOTAPE_RELEASED'
  | 'ISOTAPE_CLOSED'
  | 'ISOTAPE_WORKER_START_FAILED'
  | 'ISOTAPE_SANDBOX_UNAVAILABLE'
  | 'ISOTAPE_UNSUPPORTED_NODE'
  | 'ISOTAPE_UNSUPPORTED_PLATFORM'
  | 'ISOTAPE_BROKEN_INSTALL'
  | 'ISOTAPE_CACHE_DIRECTORY_UNSAFE';

/** What `run`, `prepare`, `shareBytes` and the constructor fail with. */
export class IsotapeError extends Error {
  readonly code: IsotapeErrorCode;
  /** Of `ISOTAPE_SETUP_FAILED`: what the setup had printed. Missing if its process ended with it. */
  // `declare`: without output there is no property either.
  declare readonly output?: Output;

  /** @internal Only isotape makes one. */
  constructor(code: IsotapeErrorCode, message: string, options?: ErrorOptions & { readonly output?: Output }) {
    super(message, options);
    this.name = "IsotapeError";
    this.code = code;
    if (options?.output !== undefined) this.output = options.output;
  }
}

/** Throw it in a host function to tell the program what went wrong. */
export class ErrorForGuest extends Error {
  // `declare`: without a code there is no property either.
  declare readonly code?: string | number;

  constructor(message: string, options?: { readonly code?: string | number }) {
    super(message);
    this.name = "ErrorForGuest";
    const code = options?.code;
    if (code === undefined) return;
    if (typeof code !== "string" && typeof code !== "number") {
      throw new TypeError("The `code` of an ErrorForGuest is a string or a number.");
    }
    this.code = code;
  }
}

export function badOption(message: string): IsotapeError {
  return new IsotapeError("ISOTAPE_BAD_OPTION", message);
}

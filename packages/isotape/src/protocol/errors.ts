/** Every way bytes from the other side can be wrong. The Rust side uses the same names. */
const reasons = {
  "truncated": "the bytes end in the middle of something, or a count is larger than what follows",
  "trailing-bytes": "the message goes on after its end",
  "bad-number": "a length or count does not fit in 32 bits",
  "bad-field": "a field has a value the format does not have",
  "bad-frame": "a frame header breaks the format",
  "too-large": "the message or value is larger than its limit",
  "unknown-tag": "no value starts with this byte",
  "too-deep": "arrays and objects are nested deeper than 100",
  "too-long": "a string is longer than V8 allows, or a key longer than 16,383 characters",
  "bad-bigint": "a bigint is too long or not in its shortest form",
  "bad-date": "a date is outside the range of `Date`",
  "bad-shared-bytes": "shared bytes, or bytes in the file of a worker, stand where they may not",
  "no-hello": "the first bytes are not isotape's greeting",
  "wrong-version":
    "the worker and this package come from different releases of isotape; install both from the same one",
  "unknown-kind": "no message of this kind goes in this direction",
  "unknown-run": "no run or preparation has this id",
  "unknown-tenant": "the process names a tenant of which it was sent no run",
  "unknown-call": "the call names a function the run was not given",
  "call-in-use": "a host call with this id is still waiting for its answer",
  "too-many-calls": "more host calls are waiting for an answer than the limit allows",
  "out-of-order": "the message cannot come at this point",
} as const;

export type ProtocolErrorReason = keyof typeof reasons;

/**
 * The worker sent bytes that are not the protocol. It is not trusted any more: end the process,
 * its runs are lost.
 */
export class ProtocolError extends Error {
  readonly reason: ProtocolErrorReason;

  constructor(reason: ProtocolErrorReason) {
    super(`The worker process broke the protocol (${reason}): ${reasons[reason]}.`);
    this.name = "ProtocolError";
    this.reason = reason;
  }
}

/** A value of the service that cannot be sent. The message names the place. */
export class ValueError extends Error {
  /** `orders[3].total`, or empty for the value itself. */
  readonly path: string;

  constructor(path: string, problem: string) {
    super(`${path === "" ? "The value" : `\`${path}\``} ${problem}`);
    this.name = "ValueError";
    this.path = path;
  }
}

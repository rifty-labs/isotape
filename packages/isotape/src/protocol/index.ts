/** The wire protocol, as docs/protocol.md describes it. Internal: not part of the public API. */
export { ProtocolError, type ProtocolErrorReason, ValueError } from "./errors.ts";
export { bodyLength, type Frame } from "./frame.ts";
export type {
  Answer,
  Call,
  Ended,
  ErrorCode,
  Outcome,
  Prepare,
  ProgramError,
  RunLimits,
  SetupLimits,
  Start,
  Unavailable,
} from "./messages.ts";
export { ANSWER_WINDOW, MAX_ERROR_TEXT } from "./messages.ts";
export { encodeInput, type FromWorker, Session } from "./session.ts";
export type { SharedBytesId } from "./value.ts";

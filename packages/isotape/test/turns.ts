import { Socket } from "node:net";
import type { TestContext } from "node:test";
import { Session } from "../src/protocol/index.ts";

/**
 * Each piece seems to take `pieceMs`, and each host call in it `callMs`. `longest` is how much of that others had to wait at a
 * time: whoever asked for a turn while a piece was read, as a request that came in then would. Without `understands` the pieces may have
 * anything in them: each byte is a message that takes `callMs`. No process takes part then, so the clock only goes on here.
 */
export function watchTurns(t: TestContext, pieceMs: number, callMs = 0, understands = true) {
  const seen = { bytes: 0, calls: 0, longest: 0, pauses: 0 };
  const now = performance.now.bind(performance);
  let ahead = 0;
  // Whole numbers, so that nothing is lost by rounding.
  t.mock.method(performance, "now", () => (understands ? Math.floor(now()) : 0) + ahead);
  let begun: number | undefined;
  const pass = (ms: number) => {
    if (begun === undefined) {
      begun = ahead;
      setImmediate(() => (begun = undefined));
    }
    ahead += ms;
    seen.longest = Math.max(seen.longest, ahead - begun);
  };
  const { receive } = Session.prototype;
  t.mock.method(Session.prototype, "receive", function (this: Session, ...[chunk, deliver, ...rest]: Parameters<typeof receive>) {
    seen.bytes += chunk.length;
    pass(pieceMs);
    if (!understands) {
      const [isOver] = rest;
      for (let at = 1; callMs > 0 && at <= chunk.length; at++) {
        seen.calls++;
        pass(callMs);
        if (at < chunk.length && isOver?.()) return chunk.subarray(at);
      }
      return undefined;
    }
    return receive.call(this, chunk, (message) => {
      if (message.type === "call") {
        seen.calls++;
        pass(callMs);
      }
      deliver(message);
    }, ...rest);
  });
  const { pause } = Socket.prototype;
  t.mock.method(Socket.prototype, "pause", function (this: Socket) {
    seen.pauses++;
    return pause.call(this);
  });
  return seen;
}

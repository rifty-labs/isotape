// Not `{ hash }`: Node before 20.12 has none, and would fail here instead of in `checkNode`, which says what to do.
import * as crypto from "node:crypto";

const KEY = crypto.randomBytes(16);

/**
 * What stands for a tenant in a worker process. Made of the name, so that a process can say of a tenant that has left long
 * ago what it has left behind, and nobody has to keep the names of all that ever came. The key is there so that whoever picks
 * names cannot pick two with one number.
 *
 * Two of 4 billion can still be the same. Those that are in a process at a time get different ones there, see `#tenant` in
 * process.ts. Otherwise it costs the wrong tenant what a mark costs, see `marked` in schedule.ts.
 *
 * Never 0, which is no tenant: see `worn-out` in docs/protocol.md.
 */
export function numberOf(tenant: string): number {
  // UTF-16, because UTF-8 makes different lone surrogates one.
  return crypto.createHash("sha256").update(KEY).update(tenant, "utf16le").digest().readUInt32LE(0) || 1;
}

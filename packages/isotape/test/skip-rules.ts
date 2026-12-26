import { readSync } from "node:fs";

/**
 * For a process that stands in for a worker, before it reads anything. On macOS the starter sends the rules of the sandbox
 * first, which such a process does not put on: docs/protocol.md, "The rules of the sandbox".
 */
export function skipRules(): void {
  if (process.platform !== "darwin") return;
  const take = (bytes: number): Buffer => {
    const taken = Buffer.alloc(bytes);
    for (let at = 0; at < bytes; ) {
      const read = readSync(0, taken.subarray(at));
      // The starter is gone.
      if (read === 0) process.exit(1);
      at += read;
    }
    return taken;
  };
  take(take(4).readUInt32LE());
}

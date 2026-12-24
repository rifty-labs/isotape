import ivm from "isolated-vm";
import type { Candidate } from "../candidate.ts";
import { HEAP_MIB } from "../work.ts";

/**
 * As the README's example does: an isolate and a context made at once, the program run asynchronously, in a thread. The
 * README's "cached data" spares the parsing of a text seen before.
 *
 * There is no `prepare`: about its snapshots the README says "You should not use this feature".
 */
export function open(): Candidate {
  const cache = new Map<string, ivm.ExternalCopy<ArrayBuffer>>();
  return {
    async run({ program, input, host, timeMs }) {
      const isolate = new ivm.Isolate({
        memoryLimit: HEAP_MIB,
        // What the README says to do in it.
        onCatastrophicError: (message) => {
          console.error(message);
          process.abort();
        },
      });
      const after = () => {
        if (!isolate.isDisposed) isolate.dispose();
      };
      try {
        const context = isolate.createContextSync();
        const cachedData = cache.get(program);
        // Its types leave `cachedData` out.
        const script: ivm.Script & { cachedData?: ivm.ExternalCopy<ArrayBuffer> } = isolate.compileScriptSync(
          `(${program})`,
          cachedData === undefined ? { produceCachedData: true } : { cachedData },
        );
        if (cachedData === undefined && script.cachedData !== undefined) cache.set(program, script.cachedData);
        const call = await script.run(context, { timeout: timeMs, reference: true });

        // The program never sees a `Reference`, which the README warns of, only a function around it.
        const names = Object.keys(host);
        const functions = names.map(
          (name, i) =>
            `${JSON.stringify(name)}: (value) =>
              $${i + 2}.apply(undefined, [value], { arguments: { copy: true }, result: { promise: true, copy: true } })`,
        );
        const value: unknown = await context.evalClosure(
          `"use strict"; return $0($1, { ${functions.join(", ")} });`,
          [
            call.derefInto(),
            new ivm.ExternalCopy(input).copyInto({ release: true, transferIn: true }),
            ...names.map((name) => new ivm.Reference(host[name])),
          ],
          { timeout: timeMs, result: { promise: true, copy: true } },
        );
        return { value, after };
      } catch (error) {
        after();
        throw error;
      }
    },
    close: async () => {},
  };
}

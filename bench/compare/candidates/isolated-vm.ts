import ivm from "isolated-vm";
import type { Candidate } from "../candidate.ts";
import { HEAP_MIB } from "../work.ts";

/**
 * As the README's example does: an isolate and a context made at once, what the program needs put into the global
 * object, and the program run asynchronously, in a thread. The README's "cached data" spares the parsing of a text seen
 * before.
 *
 * There is no `prepare`: about its snapshots the README says "You should not use this feature".
 */
export function open(): Candidate {
  const cache = new Map<string, ivm.ExternalCopy<ArrayBuffer>>();
  return {
    async run({ program, input, host, timeMs }) {
      const isolate = new ivm.Isolate({
        memoryLimit: HEAP_MIB,
        // The README: "log the error, stop serving requests, finish outstanding work", then this. No program here gets to it.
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
        // The README: "Primitives (except for `Symbol`) are always transferable".
        const primitive = typeof input !== "object" || input === null;
        context.global.setSync("input", primitive ? input : new ivm.ExternalCopy(input).copyInto({ release: true, transferIn: true }));
        // The program never sees a `Reference`, which the README warns of, only a function around it.
        const names = Object.keys(host);
        const functions = names.map(
          (name, i) =>
            `${JSON.stringify(name)}: (value) =>
              $${i}.apply(undefined, [value], { arguments: { copy: true }, result: { promise: true, copy: true } })`,
        );
        if (names.length > 0) {
          const references = names.map((name) => new ivm.Reference(host[name]));
          context.evalClosureSync(`"use strict"; globalThis.host = { ${functions.join(", ")} };`, references);
        }

        const text = `(${program})(input, ${names.length > 0 ? "host" : "{}"})`;
        const cachedData = cache.get(text);
        // Its types leave `cachedData` out.
        const script: ivm.Script & { cachedData?: ivm.ExternalCopy<ArrayBuffer> } = isolate.compileScriptSync(
          text,
          cachedData === undefined ? { produceCachedData: true } : { cachedData },
        );
        if (cachedData === undefined && script.cachedData !== undefined) cache.set(text, script.cachedData);
        const value: unknown = await script.run(context, { timeout: timeMs, promise: true, copy: true });
        return { value, after };
      } catch (error) {
        after();
        throw error;
      }
    },
    close: async () => {},
  };
}

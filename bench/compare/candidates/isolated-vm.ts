import ivm from "isolated-vm";
import type { Candidate } from "../candidate.ts";
import { HEAP_MIB } from "../work.ts";

/**
 * As the README's example does: an isolate and a context made at once, what the program needs put into the global
 * object, and the program run asynchronously, in a thread. The README's "cached data" spares the parsing of a text seen
 * before.
 *
 * About its snapshots the README says "You should not use this feature". So a prepared environment is code that runs for
 * each program, with the same "cached data".
 */
interface Environment {
  readonly text: string;
  readonly cachedData: ivm.ExternalCopy<ArrayBuffer> | undefined;
}

export function open(): Candidate {
  /** `null`: seen once. Making the data takes time, too, and a text that never comes again has nothing of it. */
  const cache = new Map<string, ivm.ExternalCopy<ArrayBuffer> | null>();
  return {
    async run({ program, input, host, prepared, kept, timeMs }) {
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
        if (prepared !== undefined) {
          // In a thread: so much text would stop the event loop for longer than the example's one line.
          const { text, cachedData } = prepared as Environment;
          const script = await isolate.compileScript(text, cachedData && { cachedData });
          await script.run(context, { release: true });
        }
        if (kept !== undefined) context.global.setSync("input", (kept as ivm.ExternalCopy<Uint8Array>).copyInto());
        else {
          // The README: "Primitives (except for `Symbol`) are always transferable".
          const primitive = typeof input !== "object" || input === null;
          context.global.setSync("input", primitive ? input : new ivm.ExternalCopy(input).copyInto({ release: true, transferIn: true }));
        }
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
          cachedData === null ? { produceCachedData: true } : cachedData && { cachedData },
        );
        if (cachedData === undefined) cache.set(text, null);
        else if (cachedData === null && script.cachedData !== undefined) cache.set(text, script.cachedData);
        const value: unknown = await script.run(context, { timeout: timeMs, promise: true, copy: true });
        return { value, after };
      } catch (error) {
        after();
        throw error;
      }
    },
    async prepare(text): Promise<Environment> {
      const isolate = new ivm.Isolate({ memoryLimit: HEAP_MIB });
      // Its types leave `cachedData` out, here too.
      const script: ivm.Script & { cachedData?: ivm.ExternalCopy<ArrayBuffer> } = await isolate.compileScript(text, { produceCachedData: true });
      isolate.dispose();
      return { text, cachedData: script.cachedData };
    },
    // The README: "SharedArrayBuffers will simply copy a reference to the existing memory". So nothing is copied for a
    // program, and each sees what the others write there.
    async keep(bytes) {
      const shared = new Uint8Array(new SharedArrayBuffer(bytes.length));
      shared.set(bytes);
      return new ivm.ExternalCopy(shared);
    },
    close: async () => {},
  };
}

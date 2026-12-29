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
  readonly cachedData: ivm.ExternalCopy<ArrayBuffer>;
}

/** Its types leave these two out, and its README has them. */
type Script = ivm.Script & { readonly cachedData?: ivm.ExternalCopy<ArrayBuffer>; readonly cachedDataRejected?: boolean };

function produced({ cachedData }: Script): ivm.ExternalCopy<ArrayBuffer> {
  if (cachedData === undefined) throw new Error("isolated-vm gave no cached data");
  return cachedData;
}
/** Else V8 would compile the text again, and nobody would see it. */
function taken(script: Script): void {
  if (script.cachedDataRejected) throw new Error("V8 did not take what it had compiled before");
}

export function open(): Candidate {
  /** `null`: seen once. Making the data takes time, too, and a text that never comes again has nothing of it. Its text stays here. */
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
          const script: Script = await isolate.compileScript(text, { cachedData });
          taken(script);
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
        const script: Script = isolate.compileScriptSync(
          text,
          cachedData === null ? { produceCachedData: true } : cachedData && { cachedData },
        );
        if (cachedData === undefined) cache.set(text, null);
        else if (cachedData === null) cache.set(text, produced(script));
        else taken(script);
        const value: unknown = await script.run(context, { timeout: timeMs, promise: true, copy: true });
        return { value, after };
      } catch (error) {
        after();
        throw error;
      }
    },
    async prepare(text): Promise<Environment> {
      const isolate = new ivm.Isolate({ memoryLimit: HEAP_MIB });
      const script: Script = await isolate.compileScript(text, { produceCachedData: true });
      const cachedData = produced(script);
      isolate.dispose();
      return { text, cachedData };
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

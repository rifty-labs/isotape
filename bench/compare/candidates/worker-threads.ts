import { Worker } from "node:worker_threads";
import type { Candidate } from "../candidate.ts";
import { HEAP_MIB } from "../work.ts";

const INSIDE = new URL("../inside/worker.cjs", import.meta.url);

/** What Node's docs of `vm` offer for code that runs often: `createCachedData`, here once the code has run. */
interface Environment {
  readonly text: string;
  readonly cachedData: Uint8Array;
}

type Message = { started: true } | { value: unknown } | { failed: string } | { call: number; name: string; with: unknown };

const shared = (bytes: Uint8Array) => {
  const copy = new Uint8Array(new SharedArrayBuffer(bytes.length));
  copy.set(bytes);
  return copy;
};

/**
 * A new worker for each program, with `resourceLimits`. Workers have no limit of time: a timer calls `terminate()`, and
 * counts from when the program starts, not from when the worker does. Its file is a CommonJS one, which starts sooner.
 * Node's SECURITY.md: "Node.js trusts the code it is asked to run."
 */
export const open = (): Candidate => ({
  run: ({ program, input, host, prepared, kept, timeMs }) =>
    new Promise((resolve, reject) => {
      const worker = new Worker(INSIDE, {
        workerData: { program, input: kept ?? input, host: Object.keys(host), environment: prepared as Environment | undefined },
        resourceLimits: { maxOldGenerationSizeMb: HEAP_MIB },
        env: {},
      });
      let timer: NodeJS.Timeout | undefined;
      let late = false;
      worker.on("message", async (message: Message) => {
        if ("started" in message) {
          timer ??= setTimeout(() => {
            late = true;
            void worker.terminate();
          }, timeMs);
        } else if ("call" in message) worker.postMessage({ answer: message.call, value: await host[message.name]!(message.with) });
        else if ("failed" in message) {
          reject(new Error(message.failed));
          void worker.terminate();
        }
        else resolve({ value: message.value, after: () => void worker.terminate() });
      });
      worker.on("error", (error) => reject(error));
      worker.on("exit", (code) => {
        clearTimeout(timer);
        reject(new Error(late ? "terminated by the timer" : `its worker ended: ${code}`));
      });
    }),
  prepare: (text, used = "") =>
    new Promise<Environment>((resolve, reject) => {
      const worker = new Worker(new URL("../inside/compile.cjs", import.meta.url), { workerData: { text, used }, env: {} });
      worker.on("message", (cachedData: Uint8Array) => {
        // Shared, so that it is not copied for each worker.
        resolve({ text, cachedData: shared(cachedData) });
        void worker.terminate();
      });
      worker.on("error", reject);
    }),
  // Node's docs: workers can share memory by "sharing `SharedArrayBuffer` instances". Each sees what the others write there.
  keep: async (bytes) => shared(bytes),
  close: async () => {},
});

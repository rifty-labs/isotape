import { Worker } from "node:worker_threads";
import type { Candidate } from "../candidate.ts";
import { HEAP_MIB } from "../work.ts";

const INSIDE = new URL("../inside/worker.cjs", import.meta.url);

type Message = { started: true } | { value: unknown } | { failed: string } | { call: number; name: string; with: unknown };

/**
 * A new worker for each program, with `resourceLimits`. Workers have no limit of time: a timer calls `terminate()`, and
 * counts from when the program starts, not from when the worker does. Its file is a CommonJS one, which starts sooner.
 * Node's SECURITY.md: "Node.js trusts the code it is asked to run."
 */
export const open = (): Candidate => ({
  run: ({ program, input, host, timeMs }) =>
    new Promise((resolve, reject) => {
      const worker = new Worker(INSIDE, {
        workerData: { program, input, host: Object.keys(host) },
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
  close: async () => {},
});

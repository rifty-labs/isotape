import { createRunner } from "run";
import type { Candidate } from "../candidate.ts";
import { HEAP_MIB } from "../work.ts";

/** It has no input. Its README: "send data through their arguments and results", of which one may have 4 MiB. */
const PART = 2 * 1024 * 1024;

/** The start of its process counts for `timeoutMs`. Its README: "rely on `cpuTimeoutMs` to stop runaway guest code". */
const START_MS = 60_000;

/** As in its README: `createRunner` with limits. Each run is a QuickJS in a process of its own, inside `bwrap`. */
export function open(): Candidate {
  const runner = createRunner();
  return {
    async run({ program, input, host, timeMs }) {
      const bytes = input instanceof Uint8Array;
      const given = !bytes
        ? // Quicker for it to read than the same as a part of the program.
          `JSON.parse(${JSON.stringify(JSON.stringify(input))})`
        : input.length <= PART
          ? "await service.part(0)"
          : `new Uint8Array(${input.length}); await Promise.all(Array.from(
              { length: ${Math.ceil(input.length / PART)} },
              async (_, i) => input.set(await service.part(i * ${PART}), i * ${PART}),
            ))`;
      const result = await runner.run({
        source: `const input = ${given}; return await (${program})(input, globalThis.host ?? {});`,
        hostFunctions: {
          ...(bytes && { service: { part: (at: number) => (input.length <= PART ? input : input.slice(at, at + PART)) } }),
          ...(Object.keys(host).length > 0 && { host: host as Record<string, (value: never) => Promise<unknown>> }),
        },
        limits: { timeoutMs: timeMs + START_MS, cpuTimeoutMs: timeMs, memoryLimitBytes: HEAP_MIB * 1024 * 1024 },
      });
      if (result.status !== "completed") throw new Error(result.status);
      return { value: result.value };
    },
    close: async () => {},
  };
}

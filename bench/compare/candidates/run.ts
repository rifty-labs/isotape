import { createRunner } from "run";
import type { Candidate } from "../candidate.ts";
import { HEAP_MIB } from "../work.ts";

/** It has no input. Its README: "send data through their arguments and results", of which one may have 4 MiB. */
const PART = 2 * 1024 * 1024;
/** So many parts on their way at once. All that wait to be written to its process may have 64 MiB as text together. */
const PARTS = 16;

/** Ready bytes, cut once. Each part has memory of its own, because `run` packs all that a part's memory has. */
interface Kept {
  readonly length: number;
  readonly parts: readonly Uint8Array[];
}

/** The start of its process counts for `timeoutMs`. Its README: "rely on `cpuTimeoutMs` to stop runaway guest code". */
const START_MS = 60_000;

/** As in its README: `createRunner` with limits. Each run is a QuickJS in a process of its own, inside `bwrap`. */
export function open(): Candidate {
  const runner = createRunner();
  return {
    async run({ program, input, host, prepared, kept, timeMs }) {
      const ready = kept as Kept | undefined;
      const bytes = ready ?? (input instanceof Uint8Array ? input : undefined);
      const part = (at: number) => {
        if (ready) return ready.parts[at / PART]!;
        const all = input as Uint8Array;
        return all.length <= PART ? all : all.slice(at, at + PART);
      };
      const given = !bytes
        ? // Quicker for it to read than the same as a part of the program.
          `JSON.parse(${JSON.stringify(JSON.stringify(input))})`
        : bytes.length <= PART
          ? "await service.part(0)"
          : `new Uint8Array(${bytes.length}); for (let at = 0; at < ${bytes.length}; at += ${PARTS * PART}) await Promise.all(Array.from(
              { length: Math.min(${PARTS}, Math.ceil((${bytes.length} - at) / ${PART})) },
              async (_, i) => input.set(await service.part(at + i * ${PART}), at + i * ${PART}),
            ))`;
      const environment = prepared as string | undefined;
      const result = await runner.run({
        source: `${environment === undefined ? "" : 'await import("environment"); '}const input = ${given}; return await (${program})(input, globalThis.host ?? {});`,
        hostFunctions: {
          ...(bytes && { service: { part } }),
          ...(Object.keys(host).length > 0 && { host: host as Record<string, (value: never) => Promise<unknown>> }),
        },
        // Its README: "Native ES modules".
        ...(environment !== undefined && {
          sourceType: "function-body",
          moduleLoader: { identity: "environment", normalize: (name: string) => name, load: () => environment },
        }),
        limits: {
          // A module counts as source, 256 KiB by default, and as what a host function gives, 4 MiB by default.
          ...(environment !== undefined && {
            maxSourceBytes: 1024 * 1024 + 2 * environment.length,
            maxHostFunctionOutputBytes: 4 * 1024 * 1024 + 2 * environment.length,
          }),
          // All answers of host functions together, 32 MiB by default. They cross as text, which is longer than the bytes.
          ...(bytes && { maxContinuationBytes: 32 * 1024 * 1024 + 2 * bytes.length }),
          timeoutMs: timeMs + START_MS, cpuTimeoutMs: timeMs, memoryLimitBytes: HEAP_MIB * 1024 * 1024,
        },
      });
      if (result.status !== "completed") throw new Error(result.status);
      return { value: result.value };
    },
    prepare: async (text) => text,
    keep: async (bytes): Promise<Kept> => ({
      length: bytes.length,
      parts: Array.from({ length: Math.ceil(bytes.length / PART) }, (_, i) => bytes.slice(i * PART, (i + 1) * PART)),
    }),
    close: async () => {},
  };
}

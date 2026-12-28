import { workerBinary } from "../../../packages/isotape/src/binary.ts";
import { Isotape, type IsotapeOptions, type PreparedEnvironment } from "../../../packages/isotape/src/index.ts";
import type { Candidate } from "../candidate.ts";
import { BUFFERS_MIB, HEAP_MIB } from "../work.ts";

/** As in the README of this repository, all options at their defaults except the placement. */
export function open(options: IsotapeOptions = {}): Candidate {
  if (!workerBinary().endsWith("/target/release/isotape-worker")) {
    throw new Error("target/debug/isotape-worker is newer than the release build. Delete it and start again.");
  }
  const isotape = new Isotape(options);
  return {
    async run({ tenant, program, input, host, prepared, kept, timeMs }) {
      const result = await isotape.run({
        tenant,
        code: `export default ${program}`,
        input: kept ?? input,
        host,
        ...(prepared !== undefined && { environment: prepared as PreparedEnvironment }),
        limits: { heapMiB: HEAP_MIB, buffersMiB: BUFFERS_MIB, cpuMs: timeMs, wallMs: timeMs },
      });
      switch (result.status) {
        case "ok":
          return { value: result.value };
        case "error":
          throw new Error(`${result.error.name}: ${result.error.message}`);
        case "limit":
          throw new Error(`limit '${result.limit}'`);
        case "lost":
          throw new Error(`'lost': ${result.reason}`);
        default:
          throw new Error(result.status);
      }
    },
    prepare: (text, used = "") => isotape.prepare({ trustedCode: text + used }),
    keep: (bytes) => isotape.shareBytes(bytes),
    close: () => isotape.close({ cancelRuns: true }),
  };
}

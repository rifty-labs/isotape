import { chmodSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createVm, hostDirMount, init, shutdown } from "secure-exec";
import { z } from "zod";
import type { Candidate } from "../candidate.ts";
import { HEAP_MIB } from "../work.ts";

/** One frame to its process does not hold 32 MiB, so bytes go in parts. */
const PART = 4 * 1024 * 1024;

/** Its docs: "Mount a host directory". A folder with one file, which every VM that needs it sees. */
function folder(name: string, content: string | Uint8Array): string {
  const path = mkdtempSync(join(tmpdir(), "secure-exec-"));
  // Its programs are a user of their own, who may not be the one that runs the service. Such a folder is for its owner alone.
  chmodSync(path, 0o755);
  writeFileSync(join(path, name), content, { mode: 0o644 });
  return path;
}

/** A host function takes one object, and needs a schema for it. */
const inputSchema = z.object({ value: z.number().nullable() });

/**
 * What its `evaluate` does: a VM for each program, disposed after it. Written out, because bytes go in as files, which
 * `evaluate` has no option for. `init()` at the start, as its docs advise. Without the shell tools it puts into a VM by
 * default (`defaultSoftware`), because no program here uses them.
 */
export async function open(): Promise<Candidate> {
  await init();
  return {
    async run({ program, input, host, prepared, kept, timeMs }) {
      const functions = Object.entries(host).map(([name, call]) => [
        name,
        {
          inputSchema,
          execute: ({ value }: { value: unknown }) => call(value),
          // Its own limit is 30 seconds. The limit here is that of the program.
          timeout: timeMs,
        },
      ]);
      // The result of a program that ran out of memory does not say so. This does.
      let reached = "";
      const vm = await createVm({
        onLimitWarning: ({ limit, fillPercent }) => {
          if (fillPercent >= 100) reached = `, at its limit ${limit}`;
        },
        defaultSoftware: false,
        mounts: [
          ...(prepared !== undefined ? [hostDirMount("/mnt/environment", prepared as string)] : []),
          ...(kept !== undefined ? [hostDirMount("/mnt/kept", kept as string)] : []),
        ],
        // It ends a program after 30 seconds of a processor by default. Some have longer here.
        limits: { jsRuntime: { v8HeapLimitMb: HEAP_MIB, cpuTimeLimitMs: Math.max(timeMs, 30_000) } },
        ...(functions.length > 0 && { hostFunctions: { service: Object.fromEntries(functions) } }),
      });
      const after = () => void vm.dispose();
      try {
        const names = Object.keys(host).map((name) => `${name}: (value) => service.${name}({ value })`);
        let given = "inputs.input";
        if (input instanceof Uint8Array) {
          const parts = Math.ceil(input.length / PART);
          await Promise.all(
            Array.from({ length: parts }, (_, i) =>
              vm.filesystem.writeFile(`/workspace/input-${i}`, input.subarray(i * PART, (i + 1) * PART)),
            ),
          );
          given = `await import("node:fs").then(({ readFileSync }) => {
            const first = readFileSync("/workspace/input-0");
            if (${parts} === 1) return new Uint8Array(first.buffer, first.byteOffset, first.length);
            const input = new Uint8Array(${input.length});
            input.set(first);
            for (let i = 1; i < ${parts}; i++) input.set(readFileSync("/workspace/input-" + i), i * ${PART});
            return input;
          })`;
        }
        if (kept !== undefined) {
          given = `await import("node:fs").then(({ readFileSync }) => {
            const all = readFileSync("/mnt/kept/bytes");
            return new Uint8Array(all.buffer, all.byteOffset, all.length);
          })`;
        }
        // CommonJS, because a library that finds a Node may look for what only such a module has.
        const environment = prepared === undefined ? "" : 'await import("/mnt/environment/environment.cjs"); ';
        const result = await vm.javascript.evaluate(`(async () => { ${environment}return (${program})(${given}, { ${names.join(", ")} }); })()`, {
          ...(!(input instanceof Uint8Array) && { inputs: { input: input as null } }),
          timeoutMs: timeMs,
          output: { capture: "stderr" },
        });
        if (result.outcome !== "succeeded") {
          // An error of the program is on stderr. A program that ran out of memory leaves "Error: null" there.
          const thrown = result.stderr?.split("\n").find((line) => /^\w*Error\b/.test(line) && line !== "Error: null");
          throw new Error((result.outcome === "failed" && thrown) || `${result.outcome}: ${result.error?.message}${reached}`);
        }
        return { value: result.value, after };
      } catch (error) {
        after();
        throw error;
      }
    },
    prepare: async (text) => folder("environment.cjs", text),
    keep: async (bytes) => folder("bytes", bytes),
    close: shutdown,
  };
}

/**
 * File reads and state buffers for equal calls of prepare on one Isotape.
 *     cargo build --release -p isotape-worker
 *     node bench/warm-prepare.ts target/release/isotape-worker
 */
import assert from "node:assert/strict";
import files from "node:fs/promises";
import { syncBuiltinESMExports } from "node:module";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { stateOf } from "../packages/isotape/src/environment.ts";
import { Keeper } from "../packages/isotape/src/kept.ts";
import { readPoolOptions, readPrepareOptions, readRunOptions } from "../packages/isotape/src/options.ts";
import { Pool } from "../packages/isotape/src/pool.ts";
import { Starter } from "../packages/isotape/src/starter.ts";

const worker = resolve(process.argv[2] ?? "target/release/isotape-worker");
const cacheDirectory = await files.realpath(await files.mkdtemp(join(tmpdir(), "isotape-warm-")));
const pool = new Pool(readPoolOptions({ cacheDirectory }), new Starter(worker), new Keeper(cacheDirectory, worker));
const request = readPrepareOptions({
  trustedCode: "globalThis.all = Array.from({ length: 750000 }, (_, i) => i + 0.5); console.log('ready');",
  limits: { heapMiB: 256, wallMs: 60_000, cpuMs: 60_000 },
});
const { open, lstat } = files;
try {
  (await pool.prepare(request)).release();
  const names = await files.readdir(cacheDirectory);
  assert.equal(names.length, 1);
  const file = join(cacheDirectory, names[0]!);
  console.log(`State file: ${(await files.stat(file)).size} bytes`);
  let checks = 0;
  files.lstat = ((...args: Parameters<typeof lstat>) => {
    if (args[0] === file) checks++;
    return lstat(...args);
  }) as typeof lstat;
  let pieces = 0;
  let bytes = 0;
  files.open = async (path, ...more) => {
    const handle = await open(path, ...more);
    if (path !== file) return handle;
    const read = handle.read.bind(handle) as (...args: unknown[]) => Promise<{ bytesRead: number }>;
    const counted = async (...args: unknown[]) => {
      const result = await read(...args);
      pieces++;
      bytes += result.bytesRead;
      return result;
    };
    return Object.assign(handle, { read: counted });
  };
  syncBuiltinESMExports();
  for (const calls of [1, 16, 32]) {
    checks = pieces = bytes = 0;
    const environments = await Promise.all(Array.from({ length: calls }, () => pool.prepare(request)));
    const buffers = new Set(environments.map((environment) => stateOf(environment)!.bytes.buffer));
    const retained = [...buffers].reduce((sum, buffer) => sum + buffer.byteLength, 0);
    const outputs = new Set(environments.map((environment) => environment.output));
    console.log({ calls, checks, pieces, bytes, buffers: buffers.size, retained, outputs: outputs.size });
    assert.equal(outputs.size, calls);
    const [environment, ...others] = environments;
    for (const other of others) other.release();
    const result = await pool.run(readRunOptions({ tenant: "one", environment, code: "export default all[17]" }));
    assert.ok(result.status === "ok" && result.value === 17.5);
    environment!.release();
  }
} finally {
  files.open = open;
  files.lstat = lstat;
  syncBuiltinESMExports();
  await pool.close(true);
  await files.rm(cacheDirectory, { recursive: true });
}

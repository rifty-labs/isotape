#!/usr/bin/env node
/**
 * End-to-End Consumer Benchmark:
 * Compares from a real Node.js consumer process:
 *   1. Shipped `@riftydev/isolate-host` (isolated-vm 7.0.2, Node worker pool)
 *   2. Prototype 2: Standalone Rust V8 worker (`rifty-v8-worker`, ptrcomp=ON, prebuilt snapshot on disk)
 *      - Cold worker spawn + runCode('console.log(1)')
 *      - Warm worker IPC + Fresh Isolate + Snapshot
 *      - Warm worker IPC + Fresh Context Snapshot
 */
import { execFileSync, spawn } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';

const WORKER_BIN = fileURLToPath(new URL('../rust-worker/target/release/rifty-v8-worker', import.meta.url));
const SNAP_PATH = fileURLToPath(new URL('../guest-prewarm-ptrcomp.snap', import.meta.url));

const med = (xs) => {
  const s = [...xs].sort((a, b) => a - b);
  return s[s.length >> 1];
};
const p95 = (xs) => {
  const s = [...xs].sort((a, b) => a - b);
  return s[Math.min(s.length - 1, Math.ceil(0.95 * s.length) - 1)];
};
const now = () => Number(process.hrtime.bigint()) / 1e6;

// 1. Cold start: spawn brand-new rifty-v8-worker process -> mmap snapshot -> run -> exit
const coldTimes = [];
let coldRss = 0;
for (let i = 0; i < 10; i++) {
  const t0 = now();
  const out = execFileSync(WORKER_BIN, ['cold-run', SNAP_PATH, 'console.log(1)'], { encoding: 'utf8' });
  const dt = now() - t0;
  const parsed = JSON.parse(out.trim());
  if (parsed.result.stdout !== '1\n' || parsed.result.exitCode !== 0) {
    throw new Error(`cold-run failed: ${out}`);
  }
  coldTimes.push(dt);
  coldRss = parsed.hwm_mib;
}
console.log(`=== End-to-End Node Consumer -> Standalone Rust V8 Worker (ptrcomp=ON) ===`);
console.log(`1) Cold process spawn + mmap snapshot + runCode('console.log(1)') (n=10):`);
console.log(`   wall med : ${med(coldTimes).toFixed(2)} ms  p95 ${p95(coldTimes).toFixed(2)} ms  | VmHWM: ${coldRss.toFixed(1)} MiB`);

// 2. Persistent Rust V8 Worker over stdin/stdout IPC (Fresh Isolate & Fresh Context)
async function benchServer(label, extraArgs) {
  const tSpawn0 = now();
  const child = spawn(WORKER_BIN, ['server', SNAP_PATH, ...extraArgs], {
    stdio: ['pipe', 'pipe', 'inherit'],
  });
  const rl = createInterface({ input: child.stdout });
  const nextLine = () => new Promise((resolve) => rl.once('line', resolve));

  const readyLine = JSON.parse(await nextLine());
  const spawnMs = now() - tSpawn0;

  let nextId = 1;
  const call = async (code) => {
    const id = nextId++;
    const t0 = now();
    child.stdin.write(JSON.stringify({ id, code }) + '\n');
    const resp = JSON.parse(await nextLine());
    return { wall: now() - t0, resp };
  };

  // Warmup
  const first = await call('console.log(1)');
  if (first.resp.result.stdout !== '1\n') throw new Error('bad warmup');

  const walls = [];
  let lastRss = 0;
  for (let i = 0; i < 30; i++) {
    const r = await call('console.log(1)');
    if (r.resp.result.stdout !== '1\n' || r.resp.result.exitCode !== 0) {
      throw new Error(`server call failed: ${JSON.stringify(r)}`);
    }
    walls.push(r.wall);
    lastRss = r.resp.rss_mib;
  }

  child.kill('SIGKILL');
  console.log(`\n2) ${label} (over Node stdin/stdout IPC, n=30):`);
  console.log(`   worker spawn -> ready : ${spawnMs.toFixed(2)} ms (idle RSS ${readyLine.rss_mib.toFixed(1)} MiB)`);
  console.log(`   first call (warm IPC) : ${first.wall.toFixed(2)} ms`);
  console.log(`   warm runCode med      : ${med(walls).toFixed(2)} ms  p95 ${p95(walls).toFixed(2)} ms | worker RSS: ${lastRss.toFixed(1)} MiB`);
}

await benchServer('Fresh Isolate + Prewarmed Snapshot', []);
await benchServer('Fresh Context Snapshot (pooled isolate)', ['--context']);

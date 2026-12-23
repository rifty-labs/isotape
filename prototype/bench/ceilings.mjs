#!/usr/bin/env node
/**
 * Absolute Physical Ceilings / Roofline Benchmark
 * Decomposes every rung from OS fork+exec -> bare V8 -> snapshot deser -> rifty runtime -> isolated-vm!
 */
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';

const now = () => Number(process.hrtime.bigint()) / 1e6;
const med = (xs) => {
  const s = [...xs].sort((a, b) => a - b);
  return s[s.length >> 1];
};
const p95 = (xs) => {
  const s = [...xs].sort((a, b) => a - b);
  return s[Math.min(s.length - 1, Math.ceil(0.95 * s.length) - 1)];
};

const RUST_PTR = './rifty-v8-worker-ptrcomp';
const RUST_NOPTR = './rifty-v8-worker-noptr';
const SNAP_PTR = './snap-minws-ptr.snap';
const SNAP_NOPTR = './snap-minws-noptr.snap';
const GUEST_MINWS = './guest-prewarm-minws.js';

console.log('======================================================================');
console.log('  ABSOLUTE PHYSICAL CEILINGS / ROOFLINE BENCHMARK');
console.log(`  Node ${process.version}, uptime: ${execFileSync('uptime', { encoding: 'utf8' }).trim()}`);
console.log('======================================================================\n');

// Build snapshots once
execFileSync(RUST_PTR, ['build-snapshot', GUEST_MINWS, SNAP_PTR, '--no-transform']);
execFileSync(RUST_NOPTR, ['build-snapshot', GUEST_MINWS, SNAP_NOPTR, '--no-transform']);

// Warm page cache first!
execFileSync('/bin/true');
execFileSync(RUST_PTR, ['bare-cold-run']);
execFileSync(RUST_PTR, ['cold-run', SNAP_PTR, 'console.log(1)']);
execFileSync(process.execPath, ['-e', 'console.log(1)']);
execFileSync(process.execPath, ['--no-node-snapshot', '-e', 'console.log(1)']);

function benchCmd(label, cmd, args, n = 15) {
  const ts = [];
  let lastOut = '';
  for (let i = 0; i < n; i++) {
    const t0 = now();
    lastOut = execFileSync(cmd, args, { encoding: 'utf8' });
    ts.push(now() - t0);
  }
  console.log(`  ${label.padEnd(52)}: med ${med(ts).toFixed(2).padStart(6)} ms  p95 ${p95(ts).toFixed(2).padStart(6)} ms  min ${Math.min(...ts).toFixed(2).padStart(6)} ms`);
  return { med: med(ts), out: lastOut };
}

console.log('=== A) COLD START LADDER (warm OS page cache, n=15 each) ===');
benchCmd('0. OS floor: /bin/true (fork+exec)', '/bin/true', [], 30);
const barePtr = benchCmd('1. Bare V8 floor: rust-v8 (ptrcomp=ON) empty 1+1', RUST_PTR, ['bare-cold-run'], 20);
const bareNoPtr = benchCmd('1b. Bare V8 floor: rust-v8 (ptrcomp=OFF) empty 1+1', RUST_NOPTR, ['bare-cold-run'], 20);
const coldPtr = benchCmd('2. Rust V8 (ptrcomp=ON) + mmap snap + console.log(1)', RUST_PTR, ['cold-run', SNAP_PTR, 'console.log(1)'], 20);
const coldNoPtr = benchCmd('2b. Rust V8 (ptrcomp=OFF) + mmap snap + console.log(1)', RUST_NOPTR, ['cold-run', SNAP_NOPTR, 'console.log(1)'], 20);
benchCmd('3. Real Node.js: node -e "console.log(1)"', process.execPath, ['-e', 'console.log(1)'], 15);
benchCmd('4. Node --no-node-snapshot -e "console.log(1)"', process.execPath, ['--no-node-snapshot', '-e', 'console.log(1)'], 15);
benchCmd('5. Node --no-node-snapshot + import isolated-vm', process.execPath, ['--no-node-snapshot', '-e', 'require("./node_modules/isolated-vm");'], 15);
benchCmd('6. Node --no-node-snapshot + ivm + read guest.js', process.execPath, ['--no-node-snapshot', '-e', 'require("./node_modules/isolated-vm"); require("node:fs").readFileSync("./isolate-host/dist/guest.js","utf8");'], 15);
benchCmd('7. Shipped @riftydev/isolate-host cold runCode(1)', process.execPath, ['--input-type=module', '-e', 'import { runCode } from "./isolate-host/dist/index.js"; await runCode("console.log(1)"); process.exit(0);'], 10);

console.log('\n  [Breakdown inside bare-cold-run (ptrcomp=ON)]:  ', barePtr.out.trim());
console.log('  [Breakdown inside cold-run mmap (ptrcomp=ON)]:  ', coldPtr.out.trim());
console.log('  [Breakdown inside cold-run mmap (ptrcomp=OFF)]: ', coldNoPtr.out.trim());

// Also decompose ONE cold isolated-vm worker internally (n=10 fresh processes)
console.log('\n=== B) EXACT DECOMPOSITION OF isolated-vm COLD START (n=10 fresh processes) ===');
const phases = { spawnToNode: [], loadIvm: [], readGuest: [], isoCtxBridge: [], compileCold: [], boot: [], run: [], total: [] };
for (let i = 0; i < 10; i++) {
  const tSpawn = now();
  const out = execFileSync(process.execPath, ['--no-node-snapshot', '-e', `
    const now = () => Number(process.hrtime.bigint()) / 1e6;
    const tNode = now();
    const ivm = require('./node_modules/isolated-vm');
    const tIvm = now();
    const src = require('node:fs').readFileSync('./isolate-host/dist/guest.js', 'utf8');
    const tRead = now();
    (async () => {
      const { createHostBridge, NATURAL_EXIT } = await import('./isolate-guest/dist/index.js');
      const iso = new ivm.Isolate({ memoryLimit: 256 });
      const ctx = await iso.createContext();
      const jail = ctx.global;
      const gf = {};
      const br = createHostBridge({ write: () => {}, fire: (id) => gf.ref?.apply(undefined, [id]), exhausted: () => {} });
      for (const [k, fn] of Object.entries(br.functions)) await jail.set('__riftyHost_' + k, new ivm.Callback(fn));
      await ctx.eval(\`{ const b={timeOrigin:\${br.timeOrigin},allowSharedArrayBuffer:true,functions:Object.freeze([])}; for(const k of \${JSON.stringify(Object.keys(br.functions))}){b[k]=globalThis['__riftyHost_'+k];delete globalThis['__riftyHost_'+k];} Object.defineProperty(globalThis,'__riftyIsolateHost',{value:Object.freeze(b),configurable:true}); }\`);
      const tBridge = now();
      const sc = await iso.compileScript(src, { filename: 'rifty-isolate-guest.js', produceCachedData: true });
      const tCompile = now();
      await sc.run(ctx);
      const tBoot = now();
      const g = await jail.get('__riftyGuest', { reference: true });
      gf.ref = await g.get('fire', { reference: true });
      const start = await g.get('run', { reference: true });
      const status = await g.get('status', { reference: true });
      await jail.delete('__riftyGuest');
      let c = await start.apply(undefined, ['console.log(1)'], { arguments: { copy: true }, result: { promise: true, copy: true } });
      while (c === NATURAL_EXIT) c = await status.apply(undefined, [], { result: { copy: true } });
      const tRun = now();
      br.close(); iso.dispose();
      console.log(JSON.stringify({
        tNode,
        loadIvm: tIvm - tNode,
        readGuest: tRead - tIvm,
        isoCtxBridge: tBridge - tRead,
        compileCold: tCompile - tBridge,
        boot: tBoot - tCompile,
        run: tRun - tBoot,
        totalInside: tRun - tNode,
      }));
    })();
  `], { encoding: 'utf8' });
  const tDone = now();
  const d = JSON.parse(out.trim());
  phases.spawnToNode.push((tDone - tSpawn) - d.totalInside);
  phases.loadIvm.push(d.loadIvm);
  phases.readGuest.push(d.readGuest);
  phases.isoCtxBridge.push(d.isoCtxBridge);
  phases.compileCold.push(d.compileCold);
  phases.boot.push(d.boot);
  phases.run.push(d.run);
  phases.total.push(tDone - tSpawn);
}
for (const [k, xs] of Object.entries(phases)) {
  console.log(`  ${k.padEnd(20)}: med ${med(xs).toFixed(2).padStart(6)} ms  p95 ${p95(xs).toFixed(2).padStart(6)} ms`);
}

console.log('\n=== C) RUST V8 PHYSICAL CEILINGS (ptrcomp=ON) ===');
process.stdout.write(execFileSync(RUST_PTR, ['ceilings', SNAP_PTR], { encoding: 'utf8' }));

console.log('\n=== D) RUST V8 PHYSICAL CEILINGS (ptrcomp=OFF) ===');
process.stdout.write(execFileSync(RUST_NOPTR, ['ceilings', SNAP_NOPTR], { encoding: 'utf8' }));

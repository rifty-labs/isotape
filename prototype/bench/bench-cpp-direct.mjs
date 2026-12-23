#!/usr/bin/env node
/**
 * Comprehensive benchmark of Prototype 1 (C++ Direct-V8 Node Addon)
 * running the REAL 8.41 MB `@riftydev/isolate-host` `dist/guest.js`.
 */
import { createRequire } from 'node:module';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const require = createRequire(import.meta.url);
const v8d = require('../cpp-addon/v8_direct.node');

const GUEST_PATH = fileURLToPath(new URL('../../../packages/isolate-host/dist/guest.js', import.meta.url));
const guestSource = readFileSync(GUEST_PATH, 'utf8');

const rssMiB = () => process.memoryUsage.rss() / (1024 * 1024);
const vmHwmMiB = () => {
  const status = readFileSync('/proc/self/status', 'utf8');
  const m = status.match(/VmHWM:\s+(\d+)\s+kB/);
  return m ? Number(m[1]) / 1024 : rssMiB();
};
const med = (xs) => {
  const s = [...xs].sort((a, b) => a - b);
  return s[s.length >> 1];
};
const p95 = (xs) => {
  const s = [...xs].sort((a, b) => a - b);
  return s[Math.min(s.length - 1, Math.ceil(0.95 * s.length) - 1)];
};

console.log(`=== Prototype 1: C++ Direct-V8 Addon (Node ${process.version}, guest.js ${(guestSource.length / 1e6).toFixed(2)} MB) ===`);
console.log(`Idle RSS (after loading addon + guest.js text): ${rssMiB().toFixed(1)} MiB\n`);

// --- Mode A: Fresh Isolate + V8 Code Cache (no snapshot) ---
v8d.setGuestSource(guestSource);
const coldA = await v8d.run('console.log(1)');
if (coldA.stdout !== '1\n' || coldA.exitCode !== 0) {
  throw new Error(`Mode A sanity failed: ${JSON.stringify(coldA)}`);
}
const runsA = [];
for (let i = 0; i < 25; i++) runsA.push(await v8d.run('console.log(1)'));
console.log('Mode A: Fresh Isolate + Code Cache (no snapshot, n=25):');
for (const k of ['isolate', 'context', 'compile', 'boot', 'run', 'dispose', 'total']) {
  const xs = runsA.map((r) => r.timings[k]);
  console.log(`   ${k.padEnd(14)}: med ${med(xs).toFixed(2)} ms  p95 ${p95(xs).toFixed(2)} ms`);
}
console.log(`   RSS: ${rssMiB().toFixed(1)} MiB\n`);

// --- Build V8 Startup Snapshot of the REAL 8.41 MB guest.js! ---
// During V8 SnapshotCreator, V8 omits globalThis.WebAssembly (it restores WebAssembly when
// deserializing the context in a live isolate). Only 4 top-level lines in ada.ts read
// WebAssembly.* at bundle load; deferring those 4 primordial captures until first URL/setUp
// keeps 100% identical behavior and primordial security while making the entire 8.41 MB
// guest.js V8-snapshot-compatible!
const guestSnapSource = guestSource.replace(
  '  var ModuleCtor = WebAssembly.Module;',
  `  var ModuleCtor;
  function __bindZlibWasm() { if (!ModuleCtor) ModuleCtor = WebAssembly.Module; }
  if (typeof WebAssembly !== "undefined") __bindZlibWasm();`
).replace(
  `  var InstanceCtor = WebAssembly.Instance;
  var ModuleCtor2 = WebAssembly.Module;
  var instanceExports = Object.getOwnPropertyDescriptor(WebAssembly.Instance.prototype, "exports")?.get;
  var memoryBuffer = Object.getOwnPropertyDescriptor(WebAssembly.Memory.prototype, "buffer")?.get;`,
  `  var InstanceCtor, ModuleCtor2, instanceExports, memoryBuffer;
  function __bindAdaWasm() {
    if (InstanceCtor) return;
    __bindZlibWasm();
    InstanceCtor = WebAssembly.Instance;
    ModuleCtor2 = WebAssembly.Module;
    instanceExports = Object.getOwnPropertyDescriptor(WebAssembly.Instance.prototype, "exports")?.get;
    memoryBuffer = Object.getOwnPropertyDescriptor(WebAssembly.Memory.prototype, "buffer")?.get;
  }
  if (typeof WebAssembly !== "undefined") __bindAdaWasm();
  globalThis.__riftyBindWasm = __bindAdaWasm;`
).replace(
  '  initSync();\n  function lexCjsStaticExports(source, id) {',
  '  if (typeof WebAssembly !== "undefined") initSync();\n  function lexCjsStaticExports(source, id) {\n    initSync();'
).replace(
  '  function setUp() {',
  '  function setUp() {\n    if (typeof globalThis.__riftyBindWasm === "function") { globalThis.__riftyBindWasm(); delete globalThis.__riftyBindWasm; }'
);
if (guestSnapSource === guestSource) throw new Error('Snapshot patch did not match guest.js');

const snap = v8d.createSnapshot(guestSnapSource, true);
console.log(`Built V8 Startup Snapshot of real guest.js: ${(snap.bytes / 1e6).toFixed(2)} MB in ${snap.buildMs.toFixed(1)} ms`);

// Verify WebAssembly + new URL() work after snapshot restore!
const wasmCheck = await v8d.run(`
  const u = new URL('https://example.com/foo?a=1');
  console.log(typeof WebAssembly, u.hostname, u.searchParams.get('a'));
`, { snapshotId: snap.id });
if (wasmCheck.stdout !== 'object example.com 1\n' || wasmCheck.exitCode !== 0) {
  throw new Error(`Post-snapshot WebAssembly/URL check failed: ${JSON.stringify(wasmCheck)}`);
}
console.log(`Verified post-snapshot WebAssembly + ada.wasm URL: ${wasmCheck.stdout.trim()}`);

// --- Mode B: Fresh Isolate + V8 Startup Snapshot ---
const sanityB = await v8d.run('console.log(6 * 7)', { snapshotId: snap.id });
if (sanityB.stdout !== '42\n' || sanityB.exitCode !== 0) {
  throw new Error(`Mode B sanity failed: ${JSON.stringify(sanityB)}`);
}
const runsB = [];
for (let i = 0; i < 25; i++) runsB.push(await v8d.run('console.log(1)', { snapshotId: snap.id }));
console.log('\nMode B: Fresh Isolate + V8 Startup Snapshot (100% isolated V8 heap, n=25):');
for (const k of ['isolate', 'context', 'run', 'dispose', 'total']) {
  const xs = runsB.map((r) => r.timings[k]);
  console.log(`   ${k.padEnd(14)}: med ${med(xs).toFixed(2)} ms  p95 ${p95(xs).toFixed(2)} ms`);
}
console.log(`   RSS: ${rssMiB().toFixed(1)} MiB`);

// --- Mode C: Pooled Isolate + Fresh Context from V8 Context Snapshot ---
const poolId = v8d.createContextPool(snap.id, 256);
const sanityC = await v8d.run('console.log(6 * 7)', { poolId });
if (sanityC.stdout !== '42\n' || sanityC.exitCode !== 0) {
  throw new Error(`Mode C sanity failed: ${JSON.stringify(sanityC)}`);
}
const runsC = [];
for (let i = 0; i < 25; i++) runsC.push(await v8d.run('console.log(1)', { poolId }));
console.log('\nMode C: Pooled Isolate + Fresh V8 Context Snapshot (n=25):');
for (const k of ['context', 'run', 'dispose', 'total']) {
  const xs = runsC.map((r) => r.timings[k]);
  console.log(`   ${k.padEnd(14)}: med ${med(xs).toFixed(2)} ms  p95 ${p95(xs).toFixed(2)} ms`);
}
console.log(`   RSS: ${rssMiB().toFixed(1)} MiB`);

// --- Bridge op microbenchmarks (Mode B: Fresh Isolate + Snapshot) ---
const bridgeTests = [
  ['performance.now() x 10,000', `const t0 = performance.now(); let s = 0; for (let i = 0; i < 10000; i++) s += performance.now(); process.stderr.write((performance.now() - t0).toFixed(3) + 'ms\\n');`],
  ['process.stdout.write("a") x 2,000', `const t0 = performance.now(); for (let i = 0; i < 2000; i++) process.stdout.write('a'); process.stderr.write((performance.now() - t0).toFixed(3) + 'ms\\n');`],
  ['crypto.getRandomValues(64B) x 2,000', `const buf = new Uint8Array(64); const t0 = performance.now(); for (let i = 0; i < 2000; i++) crypto.getRandomValues(buf); process.stderr.write((performance.now() - t0).toFixed(3) + 'ms\\n');`],
  ['setImmediate chain x 500', `const t0 = performance.now(); let n = 500; function step() { if (--n === 0) process.stderr.write((performance.now() - t0).toFixed(3) + 'ms\\n'); else setImmediate(step); } setImmediate(step);`],
];
console.log('\nBridge op microbenchmarks (Mode B, wall ms inside guest):');
for (const [label, snippet] of bridgeTests) {
  const times = [];
  for (let i = 0; i < 5; i++) {
    const r = await v8d.run(snippet, { snapshotId: snap.id });
    const m = r.stderr.match(/([\d.]+)ms/);
    if (!m) throw new Error(`${label} failed: ${JSON.stringify(r)}`);
    times.push(Number(m[1]));
  }
  console.log(`   ${label.padEnd(36)}: med ${med(times).toFixed(3)} ms`);
}

// --- 84 MiB Zero-Copy CoW memfd Template ---
const tplBuf = new Uint8Array(84 * 1024 * 1024);
for (let i = 0; i < tplBuf.length; i += 4096) tplBuf[i] = (i >> 12) & 0xff;
const tplId = v8d.createTemplate(tplBuf);
const rssBeforeTpl = rssMiB();
const tplRuns = [];
for (let i = 0; i < 5; i++) {
  // Also verify CoW write isolation: write to __tpl[0] = 99 and verify next isolate sees 0!
  const r = await v8d.run(`
    const before = __tpl[0];
    __tpl[0] = 99;
    let sum = 0;
    for (let i = 0; i < __tpl.byteLength; i += 4096) sum += __tpl[i];
    console.log(before, __tpl[0], __tpl.byteLength, sum);
  `, { snapshotId: snap.id, templateId: tplId });
  if (!r.stdout.startsWith('0 99 88080384')) throw new Error(`CoW isolation broken: ${r.stdout}`);
  tplRuns.push(r);
}
console.log(`\n84 MiB Zero-Copy CoW memfd template (n=5, verified write isolation across isolates!):`);
console.log(`   templateMap med : ${med(tplRuns.map((r) => r.timings.templateMap)).toFixed(3)} ms`);
console.log(`   total med       : ${med(tplRuns.map((r) => r.timings.total)).toFixed(2)} ms`);
console.log(`   RSS before      : ${rssBeforeTpl.toFixed(1)} MiB -> after: ${rssMiB().toFixed(1)} MiB (VmHWM: ${vmHwmMiB().toFixed(1)} MiB)`);

// --- Unhandled rejection fidelity + GC pressure ---
const rejRes = await v8d.run(`
  const e = new TypeError('bad arg');
  e.code = 'E_CUSTOM';
  e.cause = new Error('root cause');
  Promise.reject(e);
`, { snapshotId: snap.id });
console.log(`\nUnhandled rejection fidelity (exit=${rejRes.exitCode}):`);
console.log(`   has E_CUSTOM : ${rejRes.stderr.includes('E_CUSTOM')}`);
console.log(`   has cause    : ${rejRes.stderr.includes('root cause')}`);
console.log(`   stderr first 6 lines:\n${rejRes.stderr.split('\n').slice(0, 6).map((l) => '     ' + l).join('\n')}`);

// --- Timeout termination check ---
const tmoRes = await v8d.run('while (true) {}', { snapshotId: snap.id, timeoutMs: 50 });
console.log(`\nInfinite loop termination (timeoutMs=50): termination=${tmoRes.termination}, exitCode=${tmoRes.exitCode}, total=${tmoRes.timings.total.toFixed(1)} ms`);

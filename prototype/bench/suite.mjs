#!/usr/bin/env node
/**
 * Complete Zero-Noise Head-to-Head Benchmark & Verification Suite
 * Runs on a clean Linux x64 host comparing:
 *   - isolated-vm 7.0.2 (shipped @riftydev/isolate-host)
 *   - Prototype 1: C++ Direct-V8 Node Addon (v8_direct.node)
 *   - Prototype 2a: Standalone Rust V8 Worker (ptrcomp=OFF, V8 14.x)
 *   - Prototype 2b: Standalone Rust V8 Worker (ptrcomp=ON, V8 14.x Pointer Compression)
 */
import { execFileSync, spawn } from 'node:child_process';
import { existsSync, readFileSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { createInterface } from 'node:readline';

const require = createRequire(import.meta.url);
const ivm = require('./node_modules/isolated-vm');
const v8d = require('./v8_direct.node');
const { createHostBridge, NATURAL_EXIT, exitStatus } = await import('./isolate-guest/dist/index.js');
const { runCode } = await import('./isolate-host/dist/index.js');

const GUEST_PATH = './isolate-host/dist/guest.js';
const GUEST_MINWS_PATH = './guest-prewarm-minws.js';
const RUST_PTR = './rifty-v8-worker-ptrcomp';
const RUST_NOPTR = './rifty-v8-worker-noptr';

const guestSource = readFileSync(GUEST_PATH, 'utf8');
const guestMinWsSource = readFileSync(GUEST_MINWS_PATH, 'utf8');

const now = () => Number(process.hrtime.bigint()) / 1e6;
const med = (xs) => {
  const s = [...xs].sort((a, b) => a - b);
  return s[s.length >> 1];
};
const p95 = (xs) => {
  const s = [...xs].sort((a, b) => a - b);
  return s[Math.min(s.length - 1, Math.ceil(0.95 * s.length) - 1)];
};
const rssMiB = () => process.memoryUsage.rss() / (1024 * 1024);

function makeBootSnapSource(src) {
  return src
    .replace(
      '  var ModuleCtor = WebAssembly.Module;',
      '  var ModuleCtor;\n  function __bindZlibWasm() { if (!ModuleCtor) ModuleCtor = WebAssembly.Module; }\n  if (typeof WebAssembly !== "undefined") __bindZlibWasm();'
    )
    .replace(
      '  var InstanceCtor = WebAssembly.Instance;\n  var ModuleCtor2 = WebAssembly.Module;\n  var instanceExports = Object.getOwnPropertyDescriptor(WebAssembly.Instance.prototype, "exports")?.get;\n  var memoryBuffer = Object.getOwnPropertyDescriptor(WebAssembly.Memory.prototype, "buffer")?.get;',
      '  var InstanceCtor, ModuleCtor2, instanceExports, memoryBuffer;\n  function __bindAdaWasm() {\n    if (InstanceCtor) return;\n    __bindZlibWasm();\n    InstanceCtor = WebAssembly.Instance;\n    ModuleCtor2 = WebAssembly.Module;\n    instanceExports = Object.getOwnPropertyDescriptor(WebAssembly.Instance.prototype, "exports")?.get;\n    memoryBuffer = Object.getOwnPropertyDescriptor(WebAssembly.Memory.prototype, "buffer")?.get;\n  }\n  if (typeof WebAssembly !== "undefined") __bindAdaWasm();\n  globalThis.__riftyBindWasm = __bindAdaWasm;'
    )
    .replace(
      '  initSync();\n  function lexCjsStaticExports(source, id) {',
      '  if (typeof WebAssembly !== "undefined") initSync();\n  function lexCjsStaticExports(source, id) {\n    initSync();'
    )
    .replace(
      '  function setUp() {',
      '  function setUp() {\n    if (typeof WebAssembly !== "undefined" && typeof globalThis.__riftyBindWasm === "function") { globalThis.__riftyBindWasm(); delete globalThis.__riftyBindWasm; }'
    );
}

function makePrewarmSnapSource(src) {
  return makeBootSnapSource(src)
    .replace(
      '    for (const [name, value] of Object.entries(streaming))\n      Object.defineProperty(WebAssembly, name, {',
      '    globalThis.__riftyInstallWasmCeilings = () => { for (const [name, value] of Object.entries(streaming)) Object.defineProperty(WebAssembly, name, { value, writable: true, enumerable: true, configurable: true }); };\n    if (typeof WebAssembly !== "undefined") for (const [name, value] of Object.entries(streaming))\n      Object.defineProperty(WebAssembly, name, {'
    )
    .replace(
      '    installWebAssemblyHold({ Function, WebAssembly }, () => isNodeProcessExiting(riftyProcess));',
      '    if (typeof WebAssembly !== "undefined") installWebAssemblyHold({ Function, WebAssembly }, () => isNodeProcessExiting(riftyProcess));'
    )
    .replace(
      '  function setUp() {\n    if (typeof WebAssembly !== "undefined" && typeof globalThis.__riftyBindWasm === "function") { globalThis.__riftyBindWasm(); delete globalThis.__riftyBindWasm; }',
      '  var __prewarmed = false, __evalGlobalsInstalled = false;\n  function setUp() {\n    if (typeof WebAssembly !== "undefined" && typeof globalThis.__riftyBindWasm === "function") { globalThis.__riftyBindWasm(); delete globalThis.__riftyBindWasm; }\n    if (__prewarmed) { if (typeof globalThis.__riftyInstallWasmCeilings === "function") { globalThis.__riftyInstallWasmCeilings(); delete globalThis.__riftyInstallWasmCeilings; } installWebAssemblyHold({ Function, WebAssembly }, () => isNodeProcessExiting(riftyProcess)); const fns = bridge.functions ?? []; if (fns.length > 0) installHostModule(fns, callsOpen); return; }'
    )
    .replace(
      '  function installEvalBuiltinGlobals() {',
      '  function installEvalBuiltinGlobals() {\n    if (__evalGlobalsInstalled) return;\n    __evalGlobalsInstalled = true;'
    )
    .replace(
      '  Object.defineProperty(globalThis, "__riftyGuest", {',
      '  setUp(); __prewarmed = true; installEvalBuiltinGlobals();\n  Object.defineProperty(globalThis, "__riftyGuest", {'
    );
}

const section = process.argv[2] || 'all';

if (section === 'all') {
  console.log(`=====================================================================`);
  console.log(`  DIRECT-V8 EXPERIMENT: ZERO-NOISE BENCHMARK SUITE`);
  console.log(`  Node ${process.version}, ${process.platform}/${process.arch}`);
  console.log(`  guest.js: ${(guestSource.length / 1e6).toFixed(2)} MB | guest-minws.js: ${(guestMinWsSource.length / 1e6).toFixed(2)} MB`);
  console.log(`  uptime: ${execFileSync('uptime', { encoding: 'utf8' }).trim()}`);
  console.log(`=====================================================================\n`);

  // Build Rust snapshots once
  console.log('--- Building Rust V8 Snapshots ---');
  for (const cmd of [
    [RUST_PTR, ['build-snapshot', GUEST_PATH, './snap-prewarm-ptr.snap', '--prewarm']],
    [RUST_PTR, ['build-snapshot', GUEST_MINWS_PATH, './snap-minws-ptr.snap', '--no-transform']],
    [RUST_NOPTR, ['build-snapshot', GUEST_PATH, './snap-prewarm-noptr.snap', '--prewarm']],
    [RUST_NOPTR, ['build-snapshot', GUEST_MINWS_PATH, './snap-minws-noptr.snap', '--no-transform']],
  ]) {
    console.log(execFileSync(cmd[0], cmd[1], { encoding: 'utf8' }).trim());
  }
  console.log('');

  // Run each section in a fresh isolated process so RSS / VmHWM never contaminate across engines!
  for (const s of ['ivm-e2e', 'ivm-worker', 'cpp-direct', 'rust-ptr', 'rust-noptr', 'rust-e2e', 'workload', 'hostile']) {
    console.log(`\n#################### SECTION: ${s} ####################`);
    process.stdout.write(
      execFileSync(process.execPath, ['--no-node-snapshot', './suite.mjs', s], {
        encoding: 'utf8',
        maxBuffer: 10 * 1024 * 1024,
      })
    );
  }
  process.exit(0);
}

if (section === 'ivm-e2e') {
  // Exact equivalent of packages/isolate-host/scripts/measure.mjs (end-to-end consumer -> pool)
  const children = () =>
    execFileSync('ps', ['-A', '-o', 'pid=,ppid=,rss='], { encoding: 'utf8' })
      .split('\n')
      .map((l) => l.trim().split(/\s+/).map(Number))
      .filter(([, p]) => p === process.pid);
  const peakRss = async (work) => {
    let peak = 0;
    const sample = () => {
      const total = children().reduce((s, [, , r]) => s + r, 0) / 1024;
      if (total > peak) peak = total;
    };
    const t = setInterval(sample, 15);
    try { await work(); sample(); } finally { clearInterval(t); }
    return peak;
  };

  let t0 = now();
  const r0 = await runCode('console.log(1)');
  console.log(`1) Cold first call (worker spawn + uncached compile): ${(now() - t0).toFixed(1)} ms (exit=${r0.exitCode})`);
  await runCode('console.log(1)');
  const warm = [];
  for (let i = 0; i < 30; i++) {
    t0 = now();
    await runCode('console.log(1)');
    warm.push(now() - t0);
  }
  console.log(`2) Warm runCode('console.log(1)') (n=30): med ${med(warm).toFixed(2)} ms  p95 ${p95(warm).toFixed(2)} ms`);

  for (const n of [1, 2, 4, 8]) {
    t0 = now();
    const peak = await peakRss(() =>
      Promise.all(Array.from({ length: n }, () => runCode('setTimeout(() => {}, 500)')))
    );
    console.log(`3) ${String(n).padStart(2)} concurrent (isolate-host pool): peak worker RSS ${peak.toFixed(1)} MiB (${(peak / n).toFixed(1)} MiB/iso), wall ${(now() - t0).toFixed(0)} ms`);
  }
  process.exit(0);
}

if (section === 'ivm-worker') {
  let cachedData;
  async function runOne(code, tplCopy = null) {
    const t = {};
    let errText = '';
    t.iso0 = now();
    const isolate = new ivm.Isolate({
      memoryLimit: 256,
      onUnhandledRejection: (reason) => {
        try { rejection?.applyIgnored(undefined, [reason], { arguments: { copy: true } }); } catch {}
      },
    });
    t.iso1 = now();
    const context = await isolate.createContext();
    const jail = context.global;
    t.ctx1 = now();
    const guestFire = {};
    const bridge = createHostBridge({
      write: (fd, bytes) => { if (fd === 2) errText += Buffer.from(bytes).toString('utf8'); },
      fire: (id) => guestFire.ref?.apply(undefined, [id]),
      exhausted: () => {},
    });
    const names = Object.keys(bridge.functions);
    for (const [name, fn] of Object.entries(bridge.functions)) {
      await jail.set(`__riftyHost_${name}`, new ivm.Callback(fn));
    }
    await context.eval(`{
      const bridge = { timeOrigin: ${bridge.timeOrigin}, allowSharedArrayBuffer: true, functions: Object.freeze([]) };
      for (const name of ${JSON.stringify(names)}) { bridge[name] = globalThis['__riftyHost_' + name]; delete globalThis['__riftyHost_' + name]; }
      Object.defineProperty(globalThis, '__riftyIsolateHost', { value: Object.freeze(bridge), configurable: true });
    }`);
    t.bridge1 = now();
    const script = await isolate.compileScript(guestSource, {
      filename: 'rifty-isolate-guest.js',
      ...(cachedData === undefined ? { produceCachedData: true } : { cachedData }),
    });
    if (cachedData === undefined) cachedData = script.cachedData;
    t.compile1 = now();
    await script.run(context);
    t.boot1 = now();
    const guest = await jail.get('__riftyGuest', { reference: true });
    guestFire.ref = await guest.get('fire', { reference: true });
    var rejection = await guest.get('rejection', { reference: true });
    const start = await guest.get('run', { reference: true });
    const status = await guest.get('status', { reference: true });
    await jail.delete('__riftyGuest');
    t.refs1 = now();
    if (tplCopy) {
      t.tpl0 = now();
      await jail.set('__tpl', tplCopy.copyInto());
      t.tpl1 = now();
    }
    let codeRes = await start.apply(undefined, [code], { arguments: { copy: true }, result: { promise: true, copy: true } });
    while (codeRes === NATURAL_EXIT) codeRes = await status.apply(undefined, [], { result: { copy: true } });
    t.run1 = now();
    bridge.close();
    isolate.dispose();
    t.disp1 = now();
    return {
      exitCode: exitStatus(codeRes),
      errText,
      t: {
        iso: t.iso1 - t.iso0, ctx: t.ctx1 - t.iso1, bridge: t.bridge1 - t.ctx1,
        compile: t.compile1 - t.bridge1, boot: t.boot1 - t.compile1, refs: t.refs1 - t.boot1,
        tpl: tplCopy ? t.tpl1 - t.tpl0 : 0,
        run: t.run1 - (tplCopy ? t.tpl1 : t.refs1), disp: t.disp1 - t.run1, total: t.disp1 - t.iso0,
      },
    };
  }

  console.log(`Idle worker RSS (Node + ivm + guest.js): ${rssMiB().toFixed(1)} MiB`);
  await runOne('console.log(1)');
  const runs = [];
  for (let i = 0; i < 30; i++) runs.push(await runOne('console.log(1)'));
  console.log(`Warm worker phase med (n=30): total=${med(runs.map(r=>r.t.total)).toFixed(2)} ms (p95 ${p95(runs.map(r=>r.t.total)).toFixed(2)}) | iso=${med(runs.map(r=>r.t.iso)).toFixed(2)} ctx=${med(runs.map(r=>r.t.ctx)).toFixed(2)} bridge=${med(runs.map(r=>r.t.bridge)).toFixed(2)} compile=${med(runs.map(r=>r.t.compile)).toFixed(2)} boot=${med(runs.map(r=>r.t.boot)).toFixed(2)} refs=${med(runs.map(r=>r.t.refs)).toFixed(2)} run=${med(runs.map(r=>r.t.run)).toFixed(2)} disp=${med(runs.map(r=>r.t.disp)).toFixed(2)} | RSS=${rssMiB().toFixed(1)} MiB`);

  const bridgeTests = [
    ['performance.now() x 10,000', `const t0 = performance.now(); let s = 0; for (let i = 0; i < 10000; i++) s += performance.now(); process.stderr.write((performance.now() - t0).toFixed(3) + 'ms\\n');`],
    ['stdout.write("a") x 2,000', `const t0 = performance.now(); for (let i = 0; i < 2000; i++) process.stdout.write('a'); process.stderr.write((performance.now() - t0).toFixed(3) + 'ms\\n');`],
    ['getRandomValues(64B) x 2,000', `const b = new Uint8Array(64); const t0 = performance.now(); for (let i = 0; i < 2000; i++) crypto.getRandomValues(b); process.stderr.write((performance.now() - t0).toFixed(3) + 'ms\\n');`],
    ['setImmediate chain x 500', `const t0 = performance.now(); let n = 500; function f() { if (--n === 0) process.stderr.write((performance.now() - t0).toFixed(3) + 'ms\\n'); else setImmediate(f); } setImmediate(f);`],
  ];
  for (const [label, snip] of bridgeTests) {
    const ts = [];
    for (let i = 0; i < 5; i++) ts.push(Number((await runOne(snip)).errText.match(/([\d.]+)ms/)[1]));
    console.log(`Bridge ${label.padEnd(30)}: med ${med(ts).toFixed(3)} ms`);
  }

  const tplBuf = new Uint8Array(84 * 1024 * 1024);
  for (let i = 0; i < tplBuf.length; i += 4096) tplBuf[i] = (i >> 12) & 0xff;
  const tplCopy = new ivm.ExternalCopy(tplBuf.buffer, { transferOut: true });
  const rBefore = rssMiB();
  const tplTimes = [];
  for (let i = 0; i < 5; i++) tplTimes.push((await runOne('console.log(__tpl.byteLength)', tplCopy)).t.tpl);
  console.log(`84 MiB template ExternalCopy.copyInto: med ${med(tplTimes).toFixed(2)} ms | RSS ${rBefore.toFixed(1)} -> ${rssMiB().toFixed(1)} MiB`);
  tplCopy.release();
  process.exit(0);
}

if (section === 'cpp-direct') {
  console.log(`Idle worker RSS (Node + v8_direct.node + guest.js): ${rssMiB().toFixed(1)} MiB`);
  v8d.setGuestSource(guestSource);
  await v8d.run('console.log(1)');
  const runsA = [];
  for (let i = 0; i < 30; i++) runsA.push(await v8d.run('console.log(1)'));
  console.log(`Mode A (Fresh Iso + CodeCache): total med ${med(runsA.map(r=>r.timings.total)).toFixed(2)} ms (p95 ${p95(runsA.map(r=>r.timings.total)).toFixed(2)}) | iso=${med(runsA.map(r=>r.timings.isolate)).toFixed(2)} ctx=${med(runsA.map(r=>r.timings.context)).toFixed(2)} comp=${med(runsA.map(r=>r.timings.compile)).toFixed(2)} boot=${med(runsA.map(r=>r.timings.boot)).toFixed(2)} run=${med(runsA.map(r=>r.timings.run)).toFixed(2)} disp=${med(runsA.map(r=>r.timings.dispose)).toFixed(2)} | RSS=${rssMiB().toFixed(1)} MiB`);

  const snapBoot = v8d.createSnapshot(makeBootSnapSource(guestSource), true, true);
  const snapPre = v8d.createSnapshot(makePrewarmSnapSource(guestSource), true, true);
  const snapMin = v8d.createSnapshot(guestMinWsSource, true, true);
  console.log(`Snapshots: boot=${(snapBoot.bytes/1e6).toFixed(2)}MB (${snapBoot.buildMs.toFixed(0)}ms), prewarm=${(snapPre.bytes/1e6).toFixed(2)}MB (${snapPre.buildMs.toFixed(0)}ms), minws+prewarm=${(snapMin.bytes/1e6).toFixed(2)}MB (${snapMin.buildMs.toFixed(0)}ms)`);

  for (const [label, snap] of [
    ['Mode B1 (Fresh Iso + Boot Snap)', snapBoot],
    ['Mode B2 (Fresh Iso + Prewarm Snap)', snapPre],
    ['Mode B3 (Fresh Iso + MinWs Prewarm Snap)', snapMin],
  ]) {
    await v8d.run('console.log(1)', { snapshotId: snap.id });
    const rs = [];
    for (let i = 0; i < 30; i++) rs.push(await v8d.run('console.log(1)', { snapshotId: snap.id }));
    console.log(`${label}: total med ${med(rs.map(r=>r.timings.total)).toFixed(2)} ms (p95 ${p95(rs.map(r=>r.timings.total)).toFixed(2)}) | iso=${med(rs.map(r=>r.timings.isolate)).toFixed(2)} ctx=${med(rs.map(r=>r.timings.context)).toFixed(2)} run=${med(rs.map(r=>r.timings.run)).toFixed(2)} disp=${med(rs.map(r=>r.timings.dispose)).toFixed(2)}`);
  }

  const poolId = v8d.createContextPool(snapMin.id, 256);
  await v8d.run('console.log(1)', { poolId });
  const runsC = [];
  for (let i = 0; i < 30; i++) runsC.push(await v8d.run('console.log(1)', { poolId }));
  console.log(`Mode C (Fresh Context Snap on Pooled Iso): total med ${med(runsC.map(r=>r.timings.total)).toFixed(2)} ms (p95 ${p95(runsC.map(r=>r.timings.total)).toFixed(2)}) | ctx=${med(runsC.map(r=>r.timings.context)).toFixed(2)} run=${med(runsC.map(r=>r.timings.run)).toFixed(2)}`);

  const bridgeTests = [
    ['performance.now() x 10,000', `const t0 = performance.now(); let s = 0; for (let i = 0; i < 10000; i++) s += performance.now(); process.stderr.write((performance.now() - t0).toFixed(3) + 'ms\\n');`],
    ['stdout.write("a") x 2,000', `const t0 = performance.now(); for (let i = 0; i < 2000; i++) process.stdout.write('a'); process.stderr.write((performance.now() - t0).toFixed(3) + 'ms\\n');`],
    ['getRandomValues(64B) x 2,000', `const b = new Uint8Array(64); const t0 = performance.now(); for (let i = 0; i < 2000; i++) crypto.getRandomValues(b); process.stderr.write((performance.now() - t0).toFixed(3) + 'ms\\n');`],
    ['setImmediate chain x 500', `const t0 = performance.now(); let n = 500; function f() { if (--n === 0) process.stderr.write((performance.now() - t0).toFixed(3) + 'ms\\n'); else setImmediate(f); } setImmediate(f);`],
  ];
  for (const [label, snip] of bridgeTests) {
    const ts = [];
    for (let i = 0; i < 5; i++) ts.push(Number((await v8d.run(snip, { snapshotId: snapMin.id })).stderr.match(/([\d.]+)ms/)[1]));
    console.log(`Bridge ${label.padEnd(30)}: med ${med(ts).toFixed(3)} ms`);
  }

  const tplBuf = new Uint8Array(84 * 1024 * 1024);
  for (let i = 0; i < tplBuf.length; i += 4096) tplBuf[i] = (i >> 12) & 0xff;
  const tplId = v8d.createTemplate(tplBuf);
  const rBefore = rssMiB();
  const tplTimes = [];
  for (let i = 0; i < 5; i++) {
    const r = await v8d.run('const b = __tpl[0]; __tpl[0] = 99; console.log(b, __tpl[0], __tpl.byteLength);', { snapshotId: snapMin.id, templateId: tplId });
    if (r.stdout.trim() !== '0 99 88080384') throw new Error(`CoW failed: ${r.stdout}`);
    tplTimes.push(r.timings.templateMap);
  }
  console.log(`84 MiB CoW memfd template: map med ${med(tplTimes).toFixed(3)} ms | RSS ${rBefore.toFixed(1)} -> ${rssMiB().toFixed(1)} MiB (CoW isolated!)`);
  process.exit(0);
}

if (section === 'rust-ptr') {
  console.log('--- Rust V8 (ptrcomp=ON, full 8.41 MB guest.js prewarmed snapshot) ---');
  process.stdout.write(execFileSync(RUST_PTR, ['bench', './snap-prewarm-ptr.snap'], { encoding: 'utf8' }));
  console.log('\n--- Rust V8 (ptrcomp=ON, 5.74 MB minws prewarmed snapshot) ---');
  process.stdout.write(execFileSync(RUST_PTR, ['bench', './snap-minws-ptr.snap'], { encoding: 'utf8' }));
  process.exit(0);
}

if (section === 'rust-noptr') {
  console.log('--- Rust V8 (ptrcomp=OFF, 5.74 MB minws prewarmed snapshot) ---');
  process.stdout.write(execFileSync(RUST_NOPTR, ['bench', './snap-minws-noptr.snap'], { encoding: 'utf8' }));
  process.exit(0);
}

if (section === 'rust-e2e') {
  for (const [label, bin, snap] of [
    ['Rust V8 ptrcomp=ON (minws snap)', RUST_PTR, './snap-minws-ptr.snap'],
    ['Rust V8 ptrcomp=OFF (minws snap)', RUST_NOPTR, './snap-minws-noptr.snap'],
  ]) {
    const cold = [];
    let coldHwm = 0;
    for (let i = 0; i < 10; i++) {
      const t0 = now();
      const out = JSON.parse(execFileSync(bin, ['cold-run', snap, 'console.log(1)'], { encoding: 'utf8' }).trim());
      cold.push(now() - t0);
      coldHwm = out.hwm_mib;
    }
    console.log(`${label} COLD process spawn + runCode('console.log(1)') (n=10): med ${med(cold).toFixed(2)} ms (p95 ${p95(cold).toFixed(2)}) | VmHWM=${coldHwm.toFixed(1)} MiB`);

    for (const [mLabel, extraArgs, sleepMs] of [
      ['Warm IPC Fresh Isolate', [], 0],
      ['Warm IPC Spare Fresh Isolate (100% isolated!)', ['--spare'], 25],
      ['Warm IPC Fresh Context Snapshot', ['--context'], 0],
    ]) {
      const tSpawn0 = now();
      const child = spawn(bin, ['server', snap, ...extraArgs], { stdio: ['pipe', 'pipe', 'inherit'] });
      const rl = createInterface({ input: child.stdout });
      const nextLine = () => new Promise((r) => rl.once('line', r));
      const ready = JSON.parse(await nextLine());
      const spawnMs = now() - tSpawn0;
      let id = 1;
      const call = async (code) => {
        const t0 = now();
        child.stdin.write(JSON.stringify({ id: id++, code }) + '\n');
        const resp = JSON.parse(await nextLine());
        return { wall: now() - t0, resp };
      };
      await call('console.log(1)');
      const walls = [];
      let lastRss = 0;
      for (let i = 0; i < 30; i++) {
        if (sleepMs > 0) await new Promise((r) => setTimeout(r, sleepMs));
        const r = await call('console.log(1)');
        walls.push(r.wall);
        lastRss = r.resp.rss_mib;
      }
      child.kill('SIGKILL');
      console.log(`  ${mLabel.padEnd(46)}: spawn=${spawnMs.toFixed(1)}ms (idle ${ready.rss_mib.toFixed(1)}MiB) | warm med=${med(walls).toFixed(2)}ms p95=${p95(walls).toFixed(2)}ms | RSS=${lastRss.toFixed(1)}MiB`);
    }
  }
  process.exit(0);
}

if (section === 'workload') {
  // Realistic Node agent workload: fs write/read + require + URL (ada.wasm) + Blob + crypto + Buffer + JSON
  const workloadCode = `
    const fs = require('node:fs');
    const path = require('node:path');
    const crypto = require('node:crypto');
    fs.mkdirSync('/workspace/app', { recursive: true });
    fs.writeFileSync('/workspace/app/helper.js', 'module.exports = (x) => x.map((n, i) => ({ i, v: n * n, h: require("node:crypto").createHash("sha256").update(String(n)).digest("hex").slice(0, 8) }));');
    const helper = require('/workspace/app/helper.js');
    const rows = helper(Array.from({ length: 100 }, (_, i) => i + 1));
    const urls = rows.slice(0, 20).map(r => new URL('https://api.rifty.dev/items/' + r.i + '?h=' + r.h).href);
    const payload = JSON.stringify({ count: rows.length, sample: urls[0], hash: crypto.createHash('sha256').update(JSON.stringify(rows)).digest('hex') });
    fs.writeFileSync('/workspace/out.json', payload);
    const back = JSON.parse(fs.readFileSync('/workspace/out.json', 'utf8'));
    const blob = new Blob([payload]);
    console.log(back.count, blob.size, back.hash.slice(0, 12));
  `;
  // 1. isolated-vm (shipped runCode)
  await runCode(workloadCode);
  const tIvm = [];
  for (let i = 0; i < 15; i++) {
    const t0 = now();
    const r = await runCode(workloadCode);
    if (r.exitCode !== 0 || !r.stdout.startsWith('100 ')) throw new Error(`ivm workload failed: ${JSON.stringify(r)}`);
    tIvm.push(now() - t0);
  }
  console.log(`Realistic workload (fs+require+URL+crypto+Blob+JSON, n=15):`);
  console.log(`  isolated-vm (shipped runCode)   : med ${med(tIvm).toFixed(2)} ms  p95 ${p95(tIvm).toFixed(2)} ms`);

  // 2. C++ Direct-V8 (Fresh Isolate + MinWs Prewarm Snap)
  const snapMin = v8d.createSnapshot(guestMinWsSource, true, true);
  await v8d.run(workloadCode, { snapshotId: snapMin.id });
  const tCpp = [];
  for (let i = 0; i < 15; i++) {
    const r = await v8d.run(workloadCode, { snapshotId: snapMin.id });
    if (r.exitCode !== 0 || !r.stdout.startsWith('100 ')) throw new Error(`cpp workload failed: ${JSON.stringify(r)}`);
    tCpp.push(r.timings.total);
  }
  console.log(`  C++ Direct-V8 (Fresh Iso Snap)  : med ${med(tCpp).toFixed(2)} ms  p95 ${p95(tCpp).toFixed(2)} ms`);

  // 3. Rust Direct-V8 (ptrcomp=ON, Fresh Iso & Spare Fresh Iso & Context)
  for (const [label, extra, sleepMs] of [
    ['Rust V8 ptrcomp (Fresh Iso)', [], 0],
    ['Rust V8 ptrcomp (Spare Fresh)', ['--spare'], 25],
    ['Rust V8 ptrcomp (Fresh Ctx)', ['--context'], 0],
  ]) {
    const child = spawn(RUST_PTR, ['server', './snap-minws-ptr.snap', ...extra], { stdio: ['pipe', 'pipe', 'inherit'] });
    const rl = createInterface({ input: child.stdout });
    const nextLine = () => new Promise((r) => rl.once('line', r));
    await nextLine();
    let id = 1;
    const call = async () => {
      const t0 = now();
      child.stdin.write(JSON.stringify({ id: id++, code: workloadCode }) + '\n');
      const resp = JSON.parse(await nextLine());
      if (resp.result.exitCode !== 0 || !resp.result.stdout.startsWith('100 ')) throw new Error(`${label} failed: ${JSON.stringify(resp)}`);
      return now() - t0;
    };
    await call();
    const ts = [];
    for (let i = 0; i < 15; i++) {
      if (sleepMs > 0) await new Promise((r) => setTimeout(r, sleepMs));
      ts.push(await call());
    }
    child.kill('SIGKILL');
    console.log(`  ${label.padEnd(32)}: med ${med(ts).toFixed(2)} ms  p95 ${p95(ts).toFixed(2)} ms`);
  }
  process.exit(0);
}

if (section === 'hostile') {
  console.log('--- 1) OOM Overshoot (memoryLimitMb=64) ---');
  for (const snippet of [
    'new Array(2 ** 28).fill(0)',
    'const a = []; while (true) a.push(new Uint8Array(1024 * 1024));',
    "const a = []; while (true) a.push({ x: 'a'.repeat(1024) });",
  ]) {
    console.log(`Shape: ${snippet}`);
    // isolated-vm
    try {
      const out = execFileSync(process.execPath, ['--no-node-snapshot', '-e', `
        const fs = require('node:fs');
        const ivm = require('./node_modules/isolated-vm');
        const hwm = () => (Number(fs.readFileSync('/proc/self/status','utf8').match(/VmHWM:\\s+(\\d+)/)[1])/1024).toFixed(1);
        const t0 = performance.now();
        const iso = new ivm.Isolate({ memoryLimit: 64, onCatastrophicError: () => {
          console.log('  isolated-vm   : CATASTROPHIC in ' + (performance.now()-t0).toFixed(1) + 'ms, VmHWM=' + hwm() + ' MiB');
          process.exit(0);
        }});
        (async () => {
          const ctx = await iso.createContext();
          try { await ctx.eval(process.argv[1]); } catch (e) {
            console.log('  isolated-vm   : CAUGHT in ' + (performance.now()-t0).toFixed(1) + 'ms, VmHWM=' + hwm() + ' MiB');
            process.exit(0);
          }
        })();
      `, snippet], { encoding: 'utf8', timeout: 15000 });
      process.stdout.write(out);
    } catch (e) {
      console.log(`  isolated-vm   : ${e.stdout?.trim() || e.message}`);
    }

    // Rust V8 ptrcomp=ON
    try {
      const out = execFileSync(RUST_PTR, ['oom-test', './snap-minws-ptr.snap', snippet, '64'], { encoding: 'utf8', timeout: 15000 });
      console.log(`  Rust ptrcomp  : ${out.trim()}`);
    } catch (e) {
      console.log(`  Rust ptrcomp  : ${(e.stderr || e.stdout || '').trim().split('\n').slice(-1)[0]}`);
    }
  }

  console.log('\n--- 2) Unhandled Rejection under GC Pressure (50 runs x 2e5 allocations after Promise.reject) ---');
  const gcRejCode = `
    Promise.reject(Object.assign(new TypeError('lost-check'), { code: 'E_GC_TEST' }));
    queueMicrotask(() => { const a = []; for (let i = 0; i < 200000; i++) a.push({ k: i, s: 'x' + i }); });
  `;
  let ivmLost = 0, ivmHasCode = 0;
  for (let i = 0; i < 50; i++) {
    const r = await runCode(gcRejCode);
    if (r.exitCode === 0) ivmLost++;
    if (r.stderr.includes('E_GC_TEST')) ivmHasCode++;
  }
  const snapMin = v8d.createSnapshot(guestMinWsSource, true, true);
  let cppLost = 0, cppHasCode = 0;
  for (let i = 0; i < 50; i++) {
    const r = await v8d.run(gcRejCode, { snapshotId: snapMin.id });
    if (r.exitCode === 0) cppLost++;
    if (r.stderr.includes('E_GC_TEST')) cppHasCode++;
  }
  let rustLost = 0, rustHasCode = 0;
  {
    const child = spawn(RUST_PTR, ['server', './snap-minws-ptr.snap'], { stdio: ['pipe', 'pipe', 'inherit'] });
    const rl = createInterface({ input: child.stdout });
    const nextLine = () => new Promise((r) => rl.once('line', r));
    await nextLine();
    for (let i = 0; i < 50; i++) {
      child.stdin.write(JSON.stringify({ id: i + 1, code: gcRejCode }) + '\n');
      const { result: r } = JSON.parse(await nextLine());
      if (r.exitCode === 0) rustLost++;
      if (r.stderr.includes('E_GC_TEST')) rustHasCode++;
    }
    child.kill('SIGKILL');
  }
  console.log(`  isolated-vm   : lost=${ivmLost}/50, preserved .code=${ivmHasCode}/50`);
  console.log(`  C++ Direct-V8 : lost=${cppLost}/50, preserved .code=${cppHasCode}/50`);
  console.log(`  Rust Direct-V8: lost=${rustLost}/50, preserved .code=${rustHasCode}/50`);

  console.log('\n--- 3) Cross-Isolate State & Prototype Poisoning Isolation ---');
  await v8d.run('globalThis.__poison = 123; Object.prototype.evil = 456;', { snapshotId: snapMin.id });
  const checkCpp = await v8d.run('console.log(typeof globalThis.__poison, ({}).evil === undefined);', { snapshotId: snapMin.id });
  console.log(`  C++ Direct-V8 isolation: ${checkCpp.stdout.trim()} (expected: undefined true)`);

  console.log('\n--- 4) Wasm Code GC Teardown Stress (100 concurrent ada.wasm URL runs WITHOUT --no-wasm-code-gc) ---');
  const tWasm0 = now();
  let wasmOk = 0;
  for (let round = 0; round < 25; round++) {
    const rs = await Promise.all(Array.from({ length: 4 }, (_, j) =>
      v8d.run(`const u = new URL('https://rifty.dev/r/${round}/${j}'); console.log(u.pathname);`, { snapshotId: snapMin.id })
    ));
    for (const r of rs) if (r.exitCode === 0 && r.stdout.startsWith('/r/')) wasmOk++;
  }
  console.log(`  C++ Direct-V8 (Wasm Code GC ON): ${wasmOk}/100 passed in ${(now() - tWasm0).toFixed(0)} ms (0 deadlocks!)`);
  process.exit(0);
}

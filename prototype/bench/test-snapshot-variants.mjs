#!/usr/bin/env node
/**
 * Compare V8 Startup Snapshot variants on the REAL 8.41 MB guest.js:
 *  1. boot-only snapshot (kKeep vs kClear)
 *  2. prewarmed snapshot (setUp() + installEvalBuiltinGlobals() baked into snapshot! kKeep vs kClear)
 *  3. Context Snapshot (Mode C) on prewarmed snapshot!
 *  4. Minimum memoryLimitMb floor test!
 */
import { createRequire } from 'node:module';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const require = createRequire(import.meta.url);
const v8d = require('../cpp-addon/v8_direct.node');

const GUEST_PATH = fileURLToPath(new URL('../../../packages/isolate-host/dist/guest.js', import.meta.url));
const guestSource = readFileSync(GUEST_PATH, 'utf8');

const med = (xs) => {
  const s = [...xs].sort((a, b) => a - b);
  return s[s.length >> 1];
};
const p95 = (xs) => {
  const s = [...xs].sort((a, b) => a - b);
  return s[Math.min(s.length - 1, Math.ceil(0.95 * s.length) - 1)];
};

// Variant 1: boot-only snapshot (only defers the 3 top-level WebAssembly references)
function makeBootSnapSource(src) {
  return src
    .replace(
      '  var ModuleCtor = WebAssembly.Module;',
      `  var ModuleCtor;
  function __bindZlibWasm() { if (!ModuleCtor) ModuleCtor = WebAssembly.Module; }
  if (typeof WebAssembly !== "undefined") __bindZlibWasm();`
    )
    .replace(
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

// Variant 2: prewarmed snapshot — runs setUp() + installEvalBuiltinGlobals() AT SNAPSHOT TIME,
// deferring only the 2 WebAssembly hooks + per-call installHostModule to runtime!
function makePrewarmSnapSource(src) {
  let s = makeBootSnapSource(src);
  // Guard WebAssembly streaming ceilings during snapshot creation
  s = s.replace(
    `    for (const [name, value] of Object.entries(streaming))
      Object.defineProperty(WebAssembly, name, {`,
    `    globalThis.__riftyInstallWasmCeilings = () => {
      for (const [name, value] of Object.entries(streaming))
        Object.defineProperty(WebAssembly, name, {
          value, writable: true, enumerable: true, configurable: true
        });
    };
    if (typeof WebAssembly !== "undefined") for (const [name, value] of Object.entries(streaming))
      Object.defineProperty(WebAssembly, name, {`
  );
  // Guard installWebAssemblyHold during snapshot creation
  s = s.replace(
    '    installWebAssemblyHold({ Function, WebAssembly }, () => isNodeProcessExiting(riftyProcess));',
    '    if (typeof WebAssembly !== "undefined") installWebAssemblyHold({ Function, WebAssembly }, () => isNodeProcessExiting(riftyProcess));'
  );
  // Make setUp idempotent and pre-run it at snapshot creation!
  s = s.replace(
    `  function setUp() {\n    if (typeof WebAssembly !== "undefined" && typeof globalThis.__riftyBindWasm === "function") { globalThis.__riftyBindWasm(); delete globalThis.__riftyBindWasm; }`,
    `  var __prewarmed = false;
  var __evalGlobalsInstalled = false;
  function setUp() {
    if (typeof WebAssembly !== "undefined" && typeof globalThis.__riftyBindWasm === "function") { globalThis.__riftyBindWasm(); delete globalThis.__riftyBindWasm; }
    if (__prewarmed) {
      if (typeof globalThis.__riftyInstallWasmCeilings === "function") { globalThis.__riftyInstallWasmCeilings(); delete globalThis.__riftyInstallWasmCeilings; }
      installWebAssemblyHold({ Function, WebAssembly }, () => isNodeProcessExiting(riftyProcess));
      const fns = bridge.functions ?? [];
      if (fns.length > 0) installHostModule(fns, callsOpen);
      return;
    }`
  );
  s = s.replace(
    '  function installEvalBuiltinGlobals() {',
    '  function installEvalBuiltinGlobals() {\n    if (__evalGlobalsInstalled) return;\n    __evalGlobalsInstalled = true;'
  );
  // Execute setUp() + installEvalBuiltinGlobals() right before snapshot freeze!
  s = s.replace(
    '  Object.defineProperty(globalThis, "__riftyGuest", {',
    '  setUp(); __prewarmed = true; installEvalBuiltinGlobals();\n  Object.defineProperty(globalThis, "__riftyGuest", {'
  );
  return s;
}

const bootSrc = makeBootSnapSource(guestSource);
const prewarmSrc = makePrewarmSnapSource(guestSource);

for (const [label, src, keepCode] of [
  ['Boot snapshot (kKeep)', bootSrc, true],
  ['Boot snapshot (kClear)', bootSrc, false],
  ['Prewarmed setUp+eval snapshot (kKeep)', prewarmSrc, true],
  ['Prewarmed setUp+eval snapshot (kClear)', prewarmSrc, false],
]) {
  const snap = v8d.createSnapshot(src, true, keepCode);
  // Verify console.log + URL (ada.wasm) + Blob + AbortController + crypto + Buffer!
  const verify = await v8d.run(`
    const u = new URL('https://rifty.dev/x?k=42');
    const b = new Blob(['hello']);
    const ac = new AbortController();
    const h = crypto.createHash('sha256').update('rifty').digest('hex').slice(0, 8);
    console.log(u.searchParams.get('k'), b.size, ac.signal.aborted, h, Buffer.from('ok').toString());
  `, { snapshotId: snap.id });
  if (verify.exitCode !== 0 || !verify.stdout.startsWith('42 5 false ')) {
    throw new Error(`${label} verify failed: ${JSON.stringify(verify)}`);
  }

  const runsIso = [];
  for (let i = 0; i < 25; i++) runsIso.push(await v8d.run('console.log(1)', { snapshotId: snap.id }));

  const poolId = v8d.createContextPool(snap.id, 256);
  const runsCtx = [];
  for (let i = 0; i < 25; i++) runsCtx.push(await v8d.run('console.log(1)', { poolId }));

  console.log(`\n=== ${label} ===`);
  console.log(`  Snapshot size : ${(snap.bytes / 1e6).toFixed(2)} MB (built in ${snap.buildMs.toFixed(1)} ms)`);
  console.log(`  Verify APIs   : ${verify.stdout.trim()}`);
  console.log(`  Fresh Isolate : total med ${med(runsIso.map(r => r.timings.total)).toFixed(2)} ms (p95 ${p95(runsIso.map(r => r.timings.total)).toFixed(2)}) | iso=${med(runsIso.map(r => r.timings.isolate)).toFixed(2)} ctx=${med(runsIso.map(r => r.timings.context)).toFixed(2)} run=${med(runsIso.map(r => r.timings.run)).toFixed(2)} disp=${med(runsIso.map(r => r.timings.dispose)).toFixed(2)}`);
  console.log(`  Fresh Context : total med ${med(runsCtx.map(r => r.timings.total)).toFixed(2)} ms (p95 ${p95(runsCtx.map(r => r.timings.total)).toFixed(2)}) | ctx=${med(runsCtx.map(r => r.timings.context)).toFixed(2)} run=${med(runsCtx.map(r => r.timings.run)).toFixed(2)}`);

  // Test minimum memoryLimitMb floor for this snapshot!
  if (label === 'Prewarmed setUp+eval snapshot (kClear)') {
    console.log('\n  Minimum memoryLimitMb floor test (runCode("console.log(1)")):');
    for (const mb of [4, 6, 8, 10, 12, 16]) {
      const r = await v8d.run('console.log(1)', { snapshotId: snap.id, memoryLimitMb: mb });
      console.log(`    memoryLimitMb=${String(mb).padStart(2)} -> exitCode=${r.exitCode} termination=${r.termination ?? 'none'} stdout=${JSON.stringify(r.stdout)}`);
    }
  }
}

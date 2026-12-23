#!/usr/bin/env node
/**
 * Detailed phase-by-phase & operation-level baseline benchmark of `isolated-vm`
 * running the real `@riftydev/isolate-host` `dist/guest.js` bundle (8.1 MB).
 */
import { createRequire } from 'node:module';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
const ivm = createRequire(new URL('../../../packages/isolate-host/package.json', import.meta.url))('isolated-vm');
import { createHostBridge, NATURAL_EXIT, exitStatus } from '../../../packages/isolate-guest/dist/index.js';

const GUEST_PATH = fileURLToPath(new URL('../../../packages/isolate-host/dist/guest.js', import.meta.url));
const guestSource = readFileSync(GUEST_PATH, 'utf8');

const now = () => Number(process.hrtime.bigint()) / 1e6;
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

console.log(`=== isolated-vm 7.0.2 baseline (Node ${process.version}, guest.js ${(guestSource.length / 1e6).toFixed(2)} MB) ===`);
console.log(`Idle worker RSS (after loading ivm + guest.js text): ${rssMiB().toFixed(1)} MiB\n`);

let cachedData;

async function runOne(code, { memoryLimit = 256, templateCopy = null } = {}) {
  const t = {};
  let outBytes = 0;
  let errText = '';

  t.iso0 = now();
  const isolate = new ivm.Isolate({
    memoryLimit,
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
    write: (fd, bytes) => {
      outBytes += bytes.byteLength;
      if (fd === 2) errText += Buffer.from(bytes).toString('utf8');
    },
    fire: (id) => guestFire.ref?.apply(undefined, [id]),
    exhausted: () => {},
  });

  const names = Object.keys(bridge.functions);
  for (const [name, fn] of Object.entries(bridge.functions)) {
    await jail.set(`__riftyHost_${name}`, new ivm.Callback(fn));
  }
  await context.eval(`{
    const bridge = { timeOrigin: ${bridge.timeOrigin}, allowSharedArrayBuffer: true, functions: Object.freeze([]) };
    for (const name of ${JSON.stringify(names)}) {
      bridge[name] = globalThis['__riftyHost_' + name];
      delete globalThis['__riftyHost_' + name];
    }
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

  if (templateCopy) {
    t.tpl0 = now();
    await jail.set('__tpl', templateCopy.copyInto());
    t.tpl1 = now();
  }

  let codeRes = await start.apply(undefined, [code], {
    arguments: { copy: true },
    result: { promise: true, copy: true },
  });
  while (codeRes === NATURAL_EXIT) {
    codeRes = await status.apply(undefined, [], { result: { copy: true } });
  }
  t.run1 = now();

  bridge.close();
  isolate.dispose();
  t.dispose1 = now();

  return {
    exitCode: exitStatus(codeRes),
    outBytes,
    errText,
    phases: {
      isolate: t.iso1 - t.iso0,
      context: t.ctx1 - t.iso1,
      bridge: t.bridge1 - t.ctx1,
      compile: t.compile1 - t.bridge1,
      boot: t.boot1 - t.compile1,
      refs: t.refs1 - t.boot1,
      templateCopy: templateCopy ? t.tpl1 - t.tpl0 : 0,
      run: t.run1 - (templateCopy ? t.tpl1 : t.refs1),
      dispose: t.dispose1 - t.run1,
      total: t.dispose1 - t.iso0,
    },
  };
}

// 1. Cold compile call
const cold = await runOne('console.log(1)');
console.log('1) Cold call (produces V8 code cache):');
for (const [k, v] of Object.entries(cold.phases)) console.log(`   ${k.padEnd(14)}: ${v.toFixed(2)} ms`);
console.log(`   RSS after cold: ${rssMiB().toFixed(1)} MiB (cachedData: ${(cachedData.copy().byteLength / 1e6).toFixed(2)} MB)\n`);

// 2. Warm sequential calls (n=25)
const warmRuns = [];
for (let i = 0; i < 25; i++) warmRuns.push(await runOne('console.log(1)'));
console.log('2) Warm sequential runCode("console.log(1)") (n=25):');
for (const k of Object.keys(warmRuns[0].phases)) {
  if (k === 'templateCopy') continue;
  const xs = warmRuns.map((r) => r.phases[k]);
  console.log(`   ${k.padEnd(14)}: med ${med(xs).toFixed(2)} ms  p95 ${p95(xs).toFixed(2)} ms`);
}
console.log(`   RSS after 25 warm runs: ${rssMiB().toFixed(1)} MiB\n`);

// 3. Bridge op microbenchmarks (measured inside guest)
const bridgeTests = [
  ['performance.now() x 10,000', `const t0 = performance.now(); let s = 0; for (let i = 0; i < 10000; i++) s += performance.now(); console.log((performance.now() - t0).toFixed(2), s > 0);`],
  ['process.stdout.write("a") x 2,000', `const t0 = performance.now(); for (let i = 0; i < 2000; i++) process.stdout.write('a'); process.stderr.write((performance.now() - t0).toFixed(2) + 'ms\\n');`],
  ['crypto.getRandomValues(64B) x 2,000', `const buf = new Uint8Array(64); const t0 = performance.now(); for (let i = 0; i < 2000; i++) crypto.getRandomValues(buf); process.stderr.write((performance.now() - t0).toFixed(2) + 'ms\\n');`],
  ['setImmediate chain x 500', `const t0 = performance.now(); let n = 500; function step() { if (--n === 0) process.stderr.write((performance.now() - t0).toFixed(2) + 'ms\\n'); else setImmediate(step); } setImmediate(step);`],
];
console.log('3) Bridge op microbenchmarks (wall ms inside guest):');
for (const [label, snippet] of bridgeTests) {
  const times = [];
  for (let i = 0; i < 5; i++) {
    const r = await runOne(snippet);
    const m = (r.errText || '').match(/([\d.]+)ms/);
    if (m) times.push(Number(m[1]));
    else {
      // for performance.now test, grab from run phase
      times.push(r.phases.run);
    }
  }
  console.log(`   ${label.padEnd(36)}: med ${med(times).toFixed(2)} ms`);
}
// Re-run performance.now printing to stderr so we get exact inner time
{
  const times = [];
  for (let i = 0; i < 5; i++) {
    const r = await runOne(`const t0 = performance.now(); let s = 0; for (let i = 0; i < 10000; i++) s += performance.now(); process.stderr.write((performance.now() - t0).toFixed(2) + 'ms\\n');`);
    times.push(Number(r.errText.match(/([\d.]+)ms/)[1]));
  }
  console.log(`   ${'performance.now() x 10,000 (exact)'.padEnd(36)}: med ${med(times).toFixed(2)} ms (${(med(times) * 100).toFixed(1)} ns/call)`);
}

// 4. 84 MiB Template copy cost
const tplBuf = new Uint8Array(84 * 1024 * 1024);
for (let i = 0; i < tplBuf.length; i += 4096) tplBuf[i] = i & 0xff;
const tplCopy = new ivm.ExternalCopy(tplBuf.buffer, { transferOut: true });
const rssBeforeTpl = rssMiB();
const tplRuns = [];
for (let i = 0; i < 5; i++) {
  tplRuns.push(await runOne('console.log(__tpl.byteLength)', { templateCopy: tplCopy }));
}
console.log(`\n4) 84 MiB template ExternalCopy.copyInto() (n=5):`);
console.log(`   copyInto med : ${med(tplRuns.map((r) => r.phases.templateCopy)).toFixed(2)} ms`);
console.log(`   total med    : ${med(tplRuns.map((r) => r.phases.total)).toFixed(2)} ms`);
console.log(`   RSS before   : ${rssBeforeTpl.toFixed(1)} MiB -> after: ${rssMiB().toFixed(1)} MiB (VmHWM: ${vmHwmMiB().toFixed(1)} MiB)`);
tplCopy.release();

// 5. Unhandled rejection fidelity check
const rejRes = await runOne(`
  const e = new TypeError('bad arg');
  e.code = 'E_CUSTOM';
  e.cause = new Error('root cause');
  Promise.reject(e);
`);
console.log(`\n5) Unhandled rejection fidelity (exit=${rejRes.exitCode}):`);
console.log(`   has E_CUSTOM : ${rejRes.errText.includes('E_CUSTOM')}`);
console.log(`   has cause    : ${rejRes.errText.includes('root cause')}`);
console.log(`   stderr first 4 lines:\n${rejRes.errText.split('\n').slice(0, 4).map((l) => '     ' + l).join('\n')}`);

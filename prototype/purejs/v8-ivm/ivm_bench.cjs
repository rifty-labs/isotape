'use strict';
const fs = require('fs');
const { performance } = require('perf_hooks');
const ivm = require('isolated-vm');

// ---------------------------------------------------------------------------
// Standardized Pure-JS Workloads (byte-for-byte contract)
// ---------------------------------------------------------------------------
const CODE_1PLUS1 = '1 + 1';

const CODE_SIEVE = `(() => {
  const n = 200000;
  const s = new Uint8Array(n + 1);
  let count = 0;
  for (let i = 2; i <= n; i++) {
    if (!s[i]) {
      count++;
      for (let j = i * i; j <= n; j += i) s[j] = 1;
    }
  }
  return count;
})()`;

const CODE_JSON = `(() => {
  const arr = [];
  for (let i = 0; i < 2000; i++) {
    arr.push({ id: i, name: 'item_' + i, tags: ['a', 'b', 'c'], active: (i & 1) === 0, score: i * 1.25 });
  }
  const text = JSON.stringify(arr);
  const parsed = JSON.parse(text);
  let sum = 0;
  for (let i = 0; i < parsed.length; i++) {
    if (parsed[i].active) sum += parsed[i].score;
  }
  return JSON.stringify({ len: parsed.length, sum }).length;
})()`;

const CODE_HEAVY_GRAPH = `(() => {
  const nodes = [];
  for (let i = 0; i < 200000; i++) {
    const o = { id: i, left: i > 0 ? nodes[i - 1] : null, meta: { a: i, b: i + 1 } };
    nodes.push(o);
  }
  return nodes.length;
})()`;

const CODE_DENSITY_HOLD = `globalThis.__hold = (() => {
  const a = new Array(10000);
  for (let i = 0; i < 10000; i++) a[i] = { i, s: 'v' + i };
  return a;
})();
globalThis.__hold.length;`;

const CODE_NOW_10K = `(() => {
  let last = 0;
  for (let i = 0; i < 10000; i++) last = __now();
  return last >= 0 ? 1 : 0;
})()`;

const CODE_INF_LOOP = 'while (true) {}';
const CODE_MEM_BOMB = "const a = []; while (true) a.push('x'.repeat(1024));";
const CODE_LEAK_SET = 'globalThis.__leak = 123; Object.prototype.evil = 456; 1;';
const CODE_LEAK_CHECK =
  "typeof globalThis.__leak === 'undefined' && ({}).evil === undefined ? 1 : 0;";

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------
function readProcMib(key) {
  const s = fs.readFileSync('/proc/self/status', 'utf8');
  const re = new RegExp(`^${key}\\s+(\\d+)`, 'm');
  const m = s.match(re);
  return m ? Number(m[1]) / 1024 : 0;
}
function rssMib() {
  return readProcMib('VmRSS:');
}
function hwmMib() {
  return readProcMib('VmHWM:');
}

function calcStats(xs) {
  const s = [...xs].sort((a, b) => a - b);
  const n = s.length;
  const med = n === 0 ? 0 : n % 2 === 1 ? s[(n - 1) >> 1] : 0.5 * (s[n / 2 - 1] + s[n / 2]);
  const p95Idx = Math.min(Math.max(0, Math.ceil(0.95 * n) - 1), Math.max(0, n - 1));
  const p95 = n === 0 ? 0 : s[p95Idx];
  const min = n === 0 ? 0 : s[0];
  const max = n === 0 ? 0 : s[n - 1];
  const mean = n === 0 ? 0 : s.reduce((a, b) => a + b, 0) / n;
  return { n, med, p95, min, max, mean };
}

function assertEq(actual, expected, label) {
  if (actual !== expected) {
    throw new Error(`Assertion failed (${label}): got ${actual}, expected ${expected}`);
  }
}

// ---------------------------------------------------------------------------
// Subcommands
// ---------------------------------------------------------------------------
function cmdHeavyGraph() {
  const tTotal0 = performance.now();
  const iso = new ivm.Isolate({ memoryLimit: 256 });
  const ctx = iso.createContextSync();
  const te0 = performance.now();
  const val = ctx.evalSync(CODE_HEAVY_GRAPH);
  const te1 = performance.now();
  assertEq(val, 200000, 'heavy-graph');
  const rssLive = rssMib();
  ctx.release();
  iso.dispose();
  const totalMs = performance.now() - tTotal0;
  const hwm = hwmMib();
  console.log(
    JSON.stringify({
      val,
      eval_ms: te1 - te0,
      total_ms: totalMs,
      rss_live_mib: rssLive,
      hwm_mib: hwm,
    })
  );
}

function cmdDensity(mode, n) {
  if (n === 0) {
    console.log(JSON.stringify({ mode, n: 0, rss_mib: rssMib(), hwm_mib: hwmMib() }));
    return;
  }
  if (mode === 'isolates') {
    const held = [];
    for (let k = 0; k < n; k++) {
      const iso = new ivm.Isolate({ memoryLimit: 128 });
      const ctx = iso.createContextSync();
      const len = ctx.evalSync(CODE_DENSITY_HOLD);
      assertEq(len, 10000, 'density-isolates');
      held.push({ iso, ctx });
    }
    const rss = rssMib();
    const hwm = hwmMib();
    for (const h of held) {
      h.ctx.release();
      h.iso.dispose();
    }
    console.log(JSON.stringify({ mode, n, rss_mib: rss, hwm_mib: hwm }));
  } else if (mode === 'contexts') {
    const iso = new ivm.Isolate({ memoryLimit: 256 });
    const held = [];
    for (let k = 0; k < n; k++) {
      const ctx = iso.createContextSync();
      const len = ctx.evalSync(CODE_DENSITY_HOLD);
      assertEq(len, 10000, 'density-contexts');
      held.push(ctx);
    }
    const rss = rssMib();
    const hwm = hwmMib();
    for (const c of held) c.release();
    iso.dispose();
    console.log(JSON.stringify({ mode, n, rss_mib: rss, hwm_mib: hwm }));
  } else {
    throw new Error(`Unknown density mode: ${mode}`);
  }
}

function cmdOomBomb() {
  const t0 = performance.now();
  const iso = new ivm.Isolate({ memoryLimit: 64 });
  const ctx = iso.createContextSync();
  let terminatedByOom = false;
  let errMsg = '';
  try {
    ctx.evalSync(CODE_MEM_BOMB);
  } catch (err) {
    errMsg = String(err && err.message ? err.message : err);
    terminatedByOom = iso.isDisposed || /memory|disposed/i.test(errMsg);
  }
  try {
    if (!iso.isDisposed) {
      ctx.release();
      iso.dispose();
    }
  } catch {}
  const wallMs = performance.now() - t0;
  const hwmAfterBomb = hwmMib();

  // Verify next call '1 + 1' === 2 succeeds in the SAME process!
  const iso2 = new ivm.Isolate({ memoryLimit: 64 });
  const ctx2 = iso2.createContextSync();
  const recoveryVal = ctx2.evalSync(CODE_1PLUS1);
  ctx2.release();
  iso2.dispose();

  console.log(
    JSON.stringify({
      terminated_by_oom: terminatedByOom,
      error_message: errMsg,
      wall_ms: wallMs,
      hwm_mib: hwmAfterBomb,
      recovery_val: recoveryVal,
      recovery_ok: recoveryVal === 2,
    })
  );
}

function cmdBenchCore() {
  // -------------------------------------------------------------------------
  // Item 2: Warm Sandbox Create + Eval ('1 + 1'), n=50
  // -------------------------------------------------------------------------
  const warmFreshTotal = [];
  const warmFreshIsoCreate = [];
  const warmFreshCtxEval = [];
  const warmFreshDispose = [];
  for (let i = 0; i < 55; i++) {
    const t0 = performance.now();
    const iso = new ivm.Isolate({ memoryLimit: 128 });
    const t1 = performance.now();
    const ctx = iso.createContextSync();
    const val = ctx.evalSync(CODE_1PLUS1);
    const t2 = performance.now();
    assertEq(val, 2, 'warm-fresh-1plus1');
    ctx.release();
    iso.dispose();
    const t3 = performance.now();
    if (i >= 5) {
      warmFreshIsoCreate.push(t1 - t0);
      warmFreshCtxEval.push(t2 - t1);
      warmFreshDispose.push(t3 - t2);
      warmFreshTotal.push(t3 - t0);
    }
  }

  const warmPooledCtx = [];
  {
    const iso = new ivm.Isolate({ memoryLimit: 128 });
    for (let i = 0; i < 55; i++) {
      const t0 = performance.now();
      const ctx = iso.createContextSync();
      const val = ctx.evalSync(CODE_1PLUS1);
      ctx.release();
      const t1 = performance.now();
      assertEq(val, 2, 'warm-pooled-1plus1');
      if (i >= 5) warmPooledCtx.push(t1 - t0);
    }
    iso.dispose();
  }

  // -------------------------------------------------------------------------
  // Item 3: Pure JS CPU Compute — Sieve up to 200,000 (verify 17984), n=20
  // -------------------------------------------------------------------------
  const sieveFreshInner = [];
  const sieveFreshTotal = [];
  for (let i = 0; i < 23; i++) {
    const t0 = performance.now();
    const iso = new ivm.Isolate({ memoryLimit: 128 });
    const ctx = iso.createContextSync();
    const te0 = performance.now();
    const val = ctx.evalSync(CODE_SIEVE);
    const te1 = performance.now();
    assertEq(val, 17984, 'sieve-fresh');
    ctx.release();
    iso.dispose();
    const totalMs = performance.now() - t0;
    if (i >= 3) {
      sieveFreshInner.push(te1 - te0);
      sieveFreshTotal.push(totalMs);
    }
  }

  const sievePooledInner = [];
  const sievePooledTotal = [];
  {
    const iso = new ivm.Isolate({ memoryLimit: 128 });
    for (let i = 0; i < 30; i++) {
      const t0 = performance.now();
      const ctx = iso.createContextSync();
      const te0 = performance.now();
      const val = ctx.evalSync(CODE_SIEVE);
      const te1 = performance.now();
      ctx.release();
      const totalMs = performance.now() - t0;
      assertEq(val, 17984, 'sieve-pooled');
      if (i >= 10) {
        sievePooledInner.push(te1 - te0);
        sievePooledTotal.push(totalMs);
      }
    }
    iso.dispose();
  }

  // -------------------------------------------------------------------------
  // Item 4: Pure JS JSON Workload (2,000 objects, verify 26), n=20
  // -------------------------------------------------------------------------
  const jsonFreshInner = [];
  const jsonFreshTotal = [];
  for (let i = 0; i < 23; i++) {
    const t0 = performance.now();
    const iso = new ivm.Isolate({ memoryLimit: 128 });
    const ctx = iso.createContextSync();
    const te0 = performance.now();
    const val = ctx.evalSync(CODE_JSON);
    const te1 = performance.now();
    assertEq(val, 26, 'json-fresh');
    ctx.release();
    iso.dispose();
    const totalMs = performance.now() - t0;
    if (i >= 3) {
      jsonFreshInner.push(te1 - te0);
      jsonFreshTotal.push(totalMs);
    }
  }

  const jsonPooledInner = [];
  const jsonPooledTotal = [];
  {
    const iso = new ivm.Isolate({ memoryLimit: 128 });
    for (let i = 0; i < 30; i++) {
      const t0 = performance.now();
      const ctx = iso.createContextSync();
      const te0 = performance.now();
      const val = ctx.evalSync(CODE_JSON);
      const te1 = performance.now();
      ctx.release();
      const totalMs = performance.now() - t0;
      assertEq(val, 26, 'json-pooled');
      if (i >= 10) {
        jsonPooledInner.push(te1 - te0);
        jsonPooledTotal.push(totalMs);
      }
    }
    iso.dispose();
  }

  // -------------------------------------------------------------------------
  // Item 6: Host <-> Guest Boundary Calls
  // -------------------------------------------------------------------------
  const len1m = 1024 * 1024;
  const hostBuf = new Uint8Array(len1m);
  for (let i = 0; i < len1m; i++) hostBuf[i] = (i * 31 + 7) & 0xff;
  let expectedSum = 0;
  for (let i = 0; i < len1m; i += 64) expectedSum += hostBuf[i];

  const now10kMs = [];
  const xferFreshExtCopyMs = [];
  const xferReusedExtCopyMs = [];
  const echo1mMs = [];
  {
    const iso = new ivm.Isolate({ memoryLimit: 256 });
    const ctx = iso.createContextSync();
    ctx.global.setSync('__now', new ivm.Callback(() => performance.now()));
    ctx.global.setSync(
      '__echo',
      new ivm.Callback((buf) => {
        let s = 0;
        for (let i = 0; i < buf.byteLength; i += 64) s += buf[i];
        return s;
      })
    );

    // 6a: Scalar __now() x 10,000 (3 warmups + 10 runs)
    const nowScript = iso.compileScriptSync(CODE_NOW_10K);
    for (let i = 0; i < 13; i++) {
      const t0 = performance.now();
      const v = nowScript.runSync(ctx);
      const t1 = performance.now();
      assertEq(v, 1, 'now-10k');
      if (i >= 3) now10kMs.push(t1 - t0);
    }

    // 6b: 1 MiB Uint8Array host -> guest -> sum every 64th byte x 20
    const fnSum = ctx.evalSync(
      '(buf) => { let s = 0; for (let i = 0; i < buf.byteLength; i += 64) s += buf[i]; return s; }',
      { reference: true }
    );

    // 6b-1: Fresh ExternalCopy(hostBuf) + copyInto({ release: true }) (true host->guest copy)
    for (let i = 0; i < 23; i++) {
      const t0 = performance.now();
      const ext = new ivm.ExternalCopy(hostBuf);
      const got = fnSum.applySync(undefined, [ext.copyInto({ release: true })]);
      const t1 = performance.now();
      assertEq(got, expectedSum, 'xfer-fresh-extcopy');
      if (i >= 3) xferFreshExtCopyMs.push(t1 - t0);
    }

    // 6b-2: Pre-created ExternalCopy + copyInto() (template/reused copyInto)
    const preExt = new ivm.ExternalCopy(hostBuf);
    for (let i = 0; i < 23; i++) {
      const t0 = performance.now();
      const got = fnSum.applySync(undefined, [preExt.copyInto()]);
      const t1 = performance.now();
      assertEq(got, expectedSum, 'xfer-reused-extcopy');
      if (i >= 3) xferReusedExtCopyMs.push(t1 - t0);
    }

    // Bonus: Guest -> Host __echo(u8arr) 1 MiB x 20
    ctx.global.setSync('__testBuf', preExt.copyInto({ release: true }));
    const echoScript = iso.compileScriptSync('__echo(__testBuf)');
    for (let i = 0; i < 23; i++) {
      const t0 = performance.now();
      const got = echoScript.runSync(ctx);
      const t1 = performance.now();
      assertEq(got, expectedSum, 'echo-1m');
      if (i >= 3) echo1mMs.push(t1 - t0);
    }

    fnSum.release();
    ctx.release();
    iso.dispose();
  }

  // -------------------------------------------------------------------------
  // Item 8a: Infinite loop while (true) {} with timeout = 50 ms (n=5)
  // -------------------------------------------------------------------------
  const timeoutRunsMs = [];
  let timeoutAllClean = true;
  for (let i = 0; i < 5; i++) {
    const t0 = performance.now();
    const iso = new ivm.Isolate({ memoryLimit: 128 });
    const ctx = iso.createContextSync();
    let timedOut = false;
    try {
      ctx.evalSync(CODE_INF_LOOP, { timeout: 50 });
    } catch (err) {
      timedOut = /timed out/i.test(String(err && err.message ? err.message : err));
    }
    ctx.release();
    iso.dispose();
    const wall = performance.now() - t0;
    if (!timedOut) timeoutAllClean = false;
    timeoutRunsMs.push(wall);
  }

  // -------------------------------------------------------------------------
  // Item 8c: Cross-sandbox isolation
  // -------------------------------------------------------------------------
  let isoIsolationOk = false;
  {
    const iso1 = new ivm.Isolate({ memoryLimit: 128 });
    const ctx1 = iso1.createContextSync();
    assertEq(ctx1.evalSync(CODE_LEAK_SET), 1, 'leak-set-iso');
    ctx1.release();
    iso1.dispose();

    const iso2 = new ivm.Isolate({ memoryLimit: 128 });
    const ctx2 = iso2.createContextSync();
    isoIsolationOk = ctx2.evalSync(CODE_LEAK_CHECK) === 1;
    ctx2.release();
    iso2.dispose();
  }

  let ctxIsolationOk = false;
  {
    const iso = new ivm.Isolate({ memoryLimit: 128 });
    const ctx1 = iso.createContextSync();
    assertEq(ctx1.evalSync(CODE_LEAK_SET), 1, 'leak-set-ctx');
    ctx1.release();

    const ctx2 = iso.createContextSync();
    ctxIsolationOk = ctx2.evalSync(CODE_LEAK_CHECK) === 1;
    ctx2.release();
    iso.dispose();
  }

  const nowStats = calcStats(now10kMs);
  const nowNsPerCall = (nowStats.med * 1e6) / 10000.0;

  console.log(
    JSON.stringify(
      {
        engine: 'isolated-vm@7.0.2',
        node_version: process.version,
        item2_warm_create_eval: {
          fresh_isolate_total_ms: calcStats(warmFreshTotal),
          fresh_isolate_create_ms: calcStats(warmFreshIsoCreate),
          fresh_isolate_ctx_eval_ms: calcStats(warmFreshCtxEval),
          fresh_isolate_dispose_ms: calcStats(warmFreshDispose),
          pooled_context_ms: calcStats(warmPooledCtx),
        },
        item3_sieve_200k: {
          fresh_isolate: {
            inner_eval_ms: calcStats(sieveFreshInner),
            total_call_ms: calcStats(sieveFreshTotal),
          },
          pooled_context: {
            inner_eval_ms: calcStats(sievePooledInner),
            total_call_ms: calcStats(sievePooledTotal),
          },
        },
        item4_json_2k: {
          fresh_isolate: {
            inner_eval_ms: calcStats(jsonFreshInner),
            total_call_ms: calcStats(jsonFreshTotal),
          },
          pooled_context: {
            inner_eval_ms: calcStats(jsonPooledInner),
            total_call_ms: calcStats(jsonPooledTotal),
          },
        },
        item6_boundary: {
          now_10k_total_ms: nowStats,
          now_ns_per_call: nowNsPerCall,
          xfer_1mib_fresh_extcopy_ms: calcStats(xferFreshExtCopyMs),
          xfer_1mib_reused_extcopy_ms: calcStats(xferReusedExtCopyMs),
          echo_1mib_guest_to_host_ms: calcStats(echo1mMs),
          expected_sum: expectedSum,
        },
        item8a_timeout_50ms: {
          clean_termination: timeoutAllClean,
          wall_ms: calcStats(timeoutRunsMs),
          raw_ms: timeoutRunsMs,
        },
        item8c_cross_sandbox_isolation: {
          fresh_isolate_ok: isoIsolationOk,
          pooled_context_ok: ctxIsolationOk,
        },
      },
      null,
      2
    )
  );
}

const cmd = process.argv[2];
if (cmd === 'bench-core') {
  cmdBenchCore();
} else if (cmd === 'heavy-graph') {
  cmdHeavyGraph();
} else if (cmd === 'density') {
  cmdDensity(process.argv[3] || 'isolates', Number(process.argv[4] || 0));
} else if (cmd === 'oom-bomb') {
  cmdOomBomb();
} else {
  console.error('Usage: node --no-node-snapshot ivm_bench.cjs <bench-core|heavy-graph|density <isolates|contexts> <n>|oom-bomb>');
  process.exit(2);
}

# Direct V8 vs `isolated-vm` Experiment Report (`@riftydev/isolate-host`)

> **Do not quote these figures.** They are of an early prototype, from December 2026, taken with a harness of its own
> that nobody has checked since. The two sides did not do the same work. In the `runCode` tests isolated-vm, as rifty
> used it then, loaded rifty's guest code for each program, compiled before where that was possible, and ran its start
> again; the prototypes, in the modes that the summary compares, began from a snapshot taken after that start. In the
> test of `performance.now()` isolated-vm asked Node, and the prototypes answered themselves. In the template test
> isolated-vm copied the template, and the prototypes shared its memory. So "3×–450×" is no measure of isolated-vm.
> isotape next to others is in [`bench/compare`](../bench/compare/README.md).

**Date:** 2026-12-11
**Environment (Zero-Noise Reference):** Dedicated `boat` Linux x64 VM (4-core AMD EPYC, 7.8 GiB RAM, Ubuntu GLIBC 2.39, load `0.00–0.25`), Node v24.22.1, `isolated-vm@7.0.2`, `v8@158.1.0` (V8 14.x), real `@riftydev/isolate-host/dist/guest.js` (`8.41 MB`, 162,736 lines).
**Prototypes Built:**
1. **Prototype 1 — C++ Direct-V8 Node Addon** (`cpp-addon/v8_direct.cc` → `171 KB` `v8_direct.node`): links directly against Node 24's exported V8 13.6 symbols (no `isolated-vm`, no extra V8 binary).
2. **Prototype 2 — Standalone Native Rust V8 Worker** (`rust-worker/src/main.rs` → `rifty-v8-worker`, `50 MB` stripped): eliminates Node.js completely from the worker process; embeds prebuilt V8 14.x (`v8` crate) with **V8 Pointer Compression** (`ptrcomp=ON` & `ptrcomp=OFF` builds for apples-to-apples ablation).

---

## Executive Summary — Potential Unlocked by Talking to V8 Directly

Replacing `isolated-vm` with direct V8 integration unlocks **3×–450×** improvements across startup latency, memory footprint, bridge op throughput, template sharing, AND eliminates **6 documented `isolated-vm` correctness/stability bugs** currently tracked in `docs/backlog/distribution/`:

| Dimension | Shipped `isolated-vm@7.0.2` | Prototype 1: C++ Direct-V8 Addon (Node Worker) | Prototype 2: Standalone Rust V8 Worker (`ptrcomp=ON`) | Gain vs `isolated-vm` |
|---|---:|---:|---:|---|
| **Cold start** (process spawn → `runCode('console.log(1)')`) | **486.2 ms** | ~150 ms (Node spawn + load snap) | **23.98 ms** (`18.48 ms` `ptrcomp=OFF`) | **20.3× – 26.3× faster** |
| **Warm `runCode('console.log(1)')`** (Fresh Isolate) | **41.06 ms** *(steady IPC)* / **72.73 ms** *(cold-turbo worker)* | **26.75 ms** *(prewarmed snap)* | **13.24 ms** *(IPC, minws prewarmed snap)* | **3.1× faster** *(100% fresh isolate)* |
| **Warm `runCode('console.log(1)')`** (Spare Fresh Isolate) | N/A | N/A | **7.09 ms** *(IPC, 100% fresh V8 heap!)* | **5.8× faster** *(100% fresh isolate)* |
| **Warm `runCode('console.log(1)')`** (Fresh Context Snapshot) | N/A | **8.75–9.69 ms** | **4.94 ms** *(IPC, pooled isolate)* | **8.3× faster** *(shared isolate heap)* |
| **Idle worker RSS** | **73.9 MiB** *(128.4 MiB after 30 runs)* | **73.5 MiB** | **16.9 MiB** *(28.2 MiB after 30 runs)* | **4.4× less idle RAM** |
| **8 concurrent isolates peak RSS** (`setTimeout 500ms`) | **357.2 MiB** (`44.7 MiB/iso`, 2 workers) | — | **120.1 MiB** (`15.0 MiB/iso`, 1 worker!) | **3.0× less RAM** |
| **16 concurrent isolates peak RSS** (`setTimeout 500ms`) | ~714 MiB *(extrapolated 4 workers)* | — | **188.8 MiB** (`11.8 MiB/iso`, ~7.5 MiB marginal!) | **~3.8× less RAM** |
| **JS Object-Graph Heavy Workload** (400k objects + meta) | **172.3 MiB** peak RSS | — | **80.7 MiB** peak RSS (`107.3 MiB` `ptrcomp=OFF`) | **2.13× less RAM** |
| **Minimum `memoryLimitMb` floor** (`console.log(1)`) | **10–12 MiB** | **12 MiB** | **8 MiB** *(with `ptrcomp=ON` + `minws`)* | **−20% to −33% floor** |
| **`performance.now()` × 10,000** | **357.19 ms** (`35.7 µs/call`) | **1.545 ms** (`155 ns/call`) | **0.867 ms** (`87 ns/call`) | **412× faster** |
| **`process.stdout.write('a')` × 2,000** | **121.91 ms** | **2.786 ms** | **3.529 ms** | **35× – 44× faster** |
| **`crypto.getRandomValues(64B)` × 2,000** | **55.12 ms** | **2.724 ms** | **2.588 ms** | **21× faster** |
| **`setImmediate` chain × 500** | **79.56 ms** | **2.601 ms** | **1.450 ms** | **55× faster** |
| **84 MiB template attach** (`__tpl` / `restoreLayered`) | **50.21 ms**, +84 MiB RSS/isolate | **0.355–0.524 ms**, **~0 MiB** CoW RSS | **0.110 ms**, **+0.8 MiB** CoW RSS | **456× faster, ~100× less RAM** |
| **OOM Overshoot** (`new Array(2**28).fill(0)`, limit 64 MiB) | **1,203.0 MiB** VmHWM (`9.23 s`!) | **276.5 MiB** VmHWM (`1.22 s`) | **179.2 MiB** VmHWM (`1.58 s`) | **6.7× less peak RSS (−1.02 GiB!)** |
| **Unhandled rejection under GC pressure** (50 runs) | **50/50 LOST** (`0/50` `.code`) | **0/50 lost** (`50/50` `.code` + `[cause]`) | **0/50 lost** (`50/50` `.code` + `[cause]`) | **100% Node parity** |
| **Wasm Code GC teardown deadlock** (`--wasm-code-gc` ON) | Deadlocks (requires `--no-wasm-code-gc`) | **100/100 passed, 0 deadlocks** | **0 deadlocks** (thread-owned teardown) | **Eliminates deadlock class** |

---

## 1. Root-Cause Diagnosis: How `isolated-vm@7.0.2` Limits `rifty`

By inspecting `isolated-vm@7.0.2`'s C++ source (`src/isolate/environment.cc`, `allocator_nortti.cc`, `module/callback.cc`, `platform_delegate.cc`) alongside `packages/isolate-host/src/child/main.ts` and `docs/backlog/distribution/`, we pinpointed **8 structural bottlenecks** baked into `isolated-vm`:

1. **No viable V8 Startup Snapshot (`v8::SnapshotCreator`)** (`isolate-guest-load-cost-per-call.md`):
   - `isolated-vm`'s README explicitly warns against using its snapshot API.
   - Consequently, EVERY warm `runCode()` pays `compile` (7.4 ms code-cache deserialize) + `boot` (38.4 ms top-level evaluation of 8.41 MB `guest.js`: `primordials.js`, `URL`, `TextDecoder`, `Blob`, `EventTarget`, `streams`, `runtime-js`, `VFS`) + `setUp()` (~10–13 ms) = **~56 ms of pure repeated initialization per call**!
2. **Every Host Bridge Call Runs a Synchronous Cross-Thread `ThreePhaseTask`** (`src/module/callback.cc:59-153`):
   - `performance.now()`, `write()`, `random()`, `timerStart()`, `timerClear()` each serialize args → park the isolate thread → wake Node's libuv loop → enter Node's V8 isolate → run JS `createHostBridge` → serialize result → wake isolate thread.
   - Result: `performance.now()` costs **35,700 ns** instead of **87 ns** (**412× overhead**).
3. **`NearHeapLimitCallback` Grants +1 GiB Cushion** (`src/isolate/environment.cc:233`):
   - `return current_heap_limit + 1024 * 1024 * 1024;` lets `new Array(2 ** 28).fill(0)` with `memoryLimit: 64` balloon to **1,203 MiB VmHWM** over **9.2 seconds** before hitting `OOMErrorCallback` (which spins in `while (true) sleep_for(100s)`!).
   - This directly drives the unbounded `S ≈ 500 MiB` RSS overshoot documented in `isolate-host-rss-overshoot-past-ceiling.md`.
4. **Full 84 MiB Template `memcpy` Per Isolate** (`child/main.ts:472`):
   - `layer.copyInto()` allocates and copies 84 MiB into every isolate (**50.2 ms** + **84 MiB physical RAM × N concurrent isolates**).
   - Together with async isolate teardown (`RELEASE_WAIT_MS = 100`), this causes workers to cross the 256 MiB ceiling and retire after bursts of 4 template runs (`isolate-host-worker-retires-after-each-template-run.md`).
5. **Weak Unhandled Rejection Handles + `CopyThrownValue`** (`src/isolate/environment.cc:155`):
   - Stores `v8::Persistent<v8::Promise>` as **Weak** → GC drops unhandled rejections before `TaskEpilogue` (**50/50 lost** under allocation pressure in our test; forces `--no-minor-gc-task` workaround).
   - Copies the error across isolates via `CopyThrownValue` → strips `.code`, `[cause]`, custom subclasses, AND runs guest getters/Proxies in `TaskEpilogue` (`isolate-host-rejection-reason-copy.md`).
   - Delivers 1 rejection per host task → forces the `NATURAL_EXIT` status polling loop.
6. **Async Background-Thread Teardown & Global `isolate_allocator_mutex`** (`src/isolate/environment.cc:84`, `platform_delegate.cc`):
   - `IsolateTaskRunner::PostTask` locks `weak_ptr<IsolateEnvironment>` into a temporary `shared_ptr`. When a V8 background thread (Wasm Code GC) holds `WasmEngine::mutex_` and drops the last `shared_ptr`, `~IsolateEnvironment` runs `isolate->Dispose()` on that thread and deadlocks on `WasmEngine::mutex_` (`isolate-host-worker-deadlock-isolate-teardown.md`).
   - `isolate.dispose()` returns before memory is freed → forces `RELEASE_WAIT_MS = 100` polling hack in `child/main.ts`.
   - Every isolate pays for a wasted `default_context` in `IsolateCtor` before rifty calls `createContext()`.
7. **Double V8 Overhead (Node.js Worker Process) + No Pointer Compression**:
   - Spawning a Node worker costs ~100+ ms and **73.9 MiB idle RSS** before running a single isolate.
   - Node 24 ships V8 with `v8_enable_pointer_compression = 0` (64-bit tagged pointers), inflating JS object graphs by **~35–40%**.
8. **Bundle Bloat Inside Every Isolate Heap (`guest.js` = 8.41 MB unminified + eager `cjs-module-lexer` Wasm)**:
   - `dist/guest.js` is unminified (`8.41 MB` vs `5.74 MB` with `minifyWhitespace + minifySyntax`, keeping all identifiers/stack traces intact) and eagerly calls `initSync()` for `cjs-module-lexer` Wasm on every single `runCode()` even when no module is lexed.

---

## 2. Detailed Benchmark Results (Zero-Noise AMD EPYC VM)

### 2.1 Cold Start & Warm Startup Latency (`runCode('console.log(1)')`)

| Engine / Mode | Isolation Model | Cold Start (spawn→result) | Warm Latency med (p95) | Phase Breakdown (med ms) |
|---|---|---:|---:|---|
| **`isolated-vm@7.0.2`** (shipped `runCode`) | Fresh Isolate (Node worker) | **486.2 ms** | **41.06 ms** *(steady)* / 72.73 ms *(worker)* | iso 1.80, ctx 0.82, bridge 0.89, compile 7.37, **boot 38.43**, run 20.15, disp 1.02 |
| **C++ Direct-V8** Mode A (Code Cache, no snap) | Fresh Isolate (Node worker) | — | **63.35 ms** (96.60) | iso 1.07, ctx 0.55, comp 8.86, **boot 36.43**, run 15.94, disp 1.61 |
| **C++ Direct-V8** Mode B1 (Boot Snapshot, 10.72 MB) | Fresh Isolate (Node worker) | — | **37.81 ms** (58.38) | iso 11.77, ctx 3.29, run 19.90, disp 1.56 |
| **C++ Direct-V8** Mode B2 (Prewarmed Snap, 11.01 MB) | Fresh Isolate (Node worker) | — | **29.05 ms** (44.88) | iso 11.26, ctx 4.63, **run 9.84**, disp 1.38 |
| **C++ Direct-V8** Mode B3 (MinWs Prewarm, 8.33 MB) | Fresh Isolate (Node worker) | — | **26.75 ms** (37.16) | iso 10.28, ctx 4.64, run 10.18, disp 1.33 |
| **C++ Direct-V8** Mode C (Context Snapshot) | Fresh Context (Pooled Isolate) | — | **9.69 ms** (14.25) | ctx 4.98, run 3.65 |
| **Rust V8 `ptrcomp=ON`** (Prewarm Snap, 10.98 MB) | Fresh Isolate (Native worker) | — | **19.56 ms** (25.00) | iso 7.82, ctx 2.81, run 7.55, disp 0.97 |
| **Rust V8 `ptrcomp=ON`** (MinWs Prewarm, 8.31 MB) | Fresh Isolate (Native worker) | **23.98 ms** *(VmHWM 35.1 MiB)* | **13.24 ms** *(IPC)* / **17.94 ms** *(in-proc)* | iso 6.23, ctx 2.88, run 7.65, disp 1.03 |
| **Rust V8 `ptrcomp=OFF`** (MinWs Prewarm, 8.78 MB) | Fresh Isolate (Native worker) | **18.48 ms** *(VmHWM 37.0 MiB)* | **12.31 ms** *(IPC)* / **16.72 ms** *(in-proc)* | iso 6.41, ctx 2.07, run 7.11, disp 0.80 |
| **Rust V8 `ptrcomp=ON`** (**Spare Fresh Isolate**) | **100% Fresh Isolate** *(pre-deserialized off-path)* | — | **7.09 ms** *(IPC, p95 8.25)* | **run 7.65** *(iso+ctx+disp off critical path!)* |
| **Rust V8 `ptrcomp=OFF`** (**Spare Fresh Isolate**) | **100% Fresh Isolate** *(pre-deserialized off-path)* | — | **6.86 ms** *(IPC, p95 8.06)* | **run 8.33** *(iso+ctx+disp off critical path!)* |
| **Rust V8 `ptrcomp=ON`** (**Context Snapshot**) | Fresh Context (Pooled Isolate) | — | **4.94 ms** *(IPC, p95 5.85)* | ctx 2.87, run 3.09 |

### 2.2 Realistic Multi-Feature Guest Workload (`fs` + `require` + `URL` `ada.wasm` + `crypto` + `Blob` + `JSON`, n=15)

| Engine / Mode | Median Wall (ms) | p95 (ms) | Speedup |
|---|---:|---:|---:|
| `isolated-vm@7.0.2` (shipped `runCode`) | **46.45 ms** | 53.60 ms | 1.0× |
| Rust V8 `ptrcomp=ON` (Fresh Isolate over IPC) | **34.86 ms** | 38.49 ms | 1.33× |
| C++ Direct-V8 (Fresh Isolate Snapshot) | **31.09 ms** | 33.24 ms | 1.49× |
| Rust V8 `ptrcomp=ON` (Spare Fresh Isolate over IPC) | **28.44 ms** | 36.00 ms | 1.63× |
| Rust V8 `ptrcomp=ON` (Fresh Context Snapshot over IPC) | **15.76 ms** | 17.82 ms | **2.95×** |

*(Note: on this workload, ~15–20 ms is pure guest JS execution + `ada.wasm` lazy inflate/compile, which is shared across engines; Direct-V8 eliminates virtually all fixed runtime boot overhead, and Context Snapshot keeps JIT/Wasm warm across calls.)*

### 2.3 Host↔Guest Bridge Operations (Wall ms inside real `guest.js`)

| Operation | `isolated-vm@7.0.2` | C++ Direct-V8 | Rust Direct-V8 (`ptrcomp=ON`) | Speedup |
|---|---:|---:|---:|---:|
| `performance.now()` × 10,000 | **357.19 ms** | **1.545 ms** | **0.867 ms** | **412×** |
| `process.stdout.write('a')` × 2,000 | **121.91 ms** | **2.786 ms** | **3.529 ms** | **35×–44×** |
| `crypto.getRandomValues(64B)` × 2,000 | **55.12 ms** | **2.724 ms** | **2.588 ms** | **21×** |
| `setImmediate` chain × 500 | **79.56 ms** | **2.601 ms** | **1.450 ms** | **55×** |

### 2.4 Memory Footprint, Concurrency Scaling & V8 Pointer Compression Ablation

#### Concurrent Fresh Isolates (`setTimeout(() => {}, 500)`)

| Concurrent Isolates | `isolated-vm@7.0.2` (Node pool) | Rust V8 `ptrcomp=OFF` (minws) | Rust V8 `ptrcomp=ON` (minws) | RAM Savings (`ptrcomp=ON` vs `ivm`) |
|---:|---:|---:|---:|---:|
| Idle worker | 73.9 MiB | 17.0 MiB | **16.9 MiB** | **4.4× less** |
| 1 concurrent | 129.1 MiB (608 ms) | 89.9 MiB (516 ms) | **68.5 MiB** (519 ms) | **1.88× less** |
| 2 concurrent | 147.3 MiB (698 ms) | 98.9 MiB (516 ms) | **75.7 MiB** (530 ms) | **1.95× less** |
| 4 concurrent | 182.6 MiB (717 ms) | 116.7 MiB (530 ms) | **90.5 MiB** (532 ms) | **2.02× less** |
| 8 concurrent | 357.2 MiB (1242 ms) | 152.4 MiB (546 ms) | **120.1 MiB** (547 ms) | **2.97× less** |
| 16 concurrent | *(~714 MiB est., 4 workers)* | 233.1 MiB (561 ms) | **188.8 MiB** (579 ms) | **~3.8× less** |
| **Marginal RSS / isolate** | **~25–35 MiB** | **~9.5 MiB** | **~7.5 MiB** | **~3.5×–4.5× higher density** |

#### JS Object-Graph Heavy Workload (400,000 nodes + 400,000 nested `meta` objects = 800k live JS objects)

| Engine | Peak Worker RSS | Delta vs `isolated-vm` |
|---|---:|---|
| `isolated-vm@7.0.2` (Node worker, `ptrcomp=OFF`) | **172.3 MiB** | baseline |
| Rust V8 Standalone (`ptrcomp=OFF`) | **107.3 MiB** | **−65.0 MiB** (−38% — removing Node.js!) |
| Rust V8 Standalone (`ptrcomp=ON`) | **80.7 MiB** | **−91.6 MiB** (−53% total; **−26.6 MiB** from Pointer Compression alone!) |

#### 84 MiB Template Layer Sharing (`restoreLayered` `ArrayBuffer`)

| Mechanism | Attach Latency (med) | RSS Delta per Isolate | Write Isolation |
|---|---:|---|---|
| `isolated-vm` `ExternalCopy.copyInto()` | **50.21 ms** | **+84 MiB** copied per isolate (336 MiB for 4 concurrent!) | Copy |
| Direct-V8 C++ (`memfd` + `MAP_PRIVATE` CoW) | **0.355–0.524 ms** | **~0 MiB** physical pages shared until written | Verified (`__tpl[0]=99` invisible to next isolate!) |
| Direct-V8 Rust (`memfd` + `MAP_PRIVATE` CoW) | **0.110 ms** | **+0.8 MiB** | Verified (`__tpl[0]=99` invisible to next isolate!) |

---

## 3. Fidelity, Security & Hostile-Guest Verification

| Hostile Test | `isolated-vm@7.0.2` | Prototype 1 (C++ Direct-V8) | Prototype 2 (Rust Direct-V8 `ptrcomp=ON`) |
|---|---|---|---|
| OOM: `new Array(2 ** 28).fill(0)` (`limit=64 MiB`) | **1,203.0 MiB VmHWM**, 9,231 ms, hangs/catastrophic | **276.5 MiB VmHWM**, 1,216 ms, clean `_exit(137)` | **179.2 MiB VmHWM**, 1,584 ms, clean `_exit(137)` |
| OOM: `while(true) a.push(new Uint8Array(1 MiB))` (`64 MiB`) | Caught in 10.5 ms, VmHWM 51.4 MiB | Recovered in-process (87.9 ms, RSS drops via `malloc_trim`), next call OK | Recovered in-process (**24.7 ms**, **VmHWM 36.2 MiB**), next call `"42\n"` |
| OOM: `while(true) a.push({ x: 'a'.repeat(1024) })` (`64 MiB`) | Caught in 368 ms, VmHWM 156.9 MiB | Recovered in-process (281 ms, VmHWM 182.5 MiB), next call OK | Recovered in-process (400 ms, **VmHWM 108.4 MiB**), next call `"42\n"` |
| Unhandled rejection + 200k allocs GC pressure (50 runs) | **50/50 LOST** (exit 0!), **0/50 `.code`** | **0/50 lost**, **50/50 `.code` + `[cause]`** | **0/50 lost**, **50/50 `.code` + `[cause]`** |
| Infinite loop `while(true){}` (`timeoutMs=50`) | Terminates via `dispose()` | `termination='timeout'`, 61.8 ms | `termination='timeout'`, 60.6 ms |
| Cross-isolate prototype & global poisoning | Isolated | Isolated (`undefined true`) | Isolated (`undefined true`) |
| Wasm Code GC teardown stress (100× `new URL` concurrent, `--wasm-code-gc` ON) | Deadlocks without `--no-wasm-code-gc` | **100/100 passed in 1,047 ms, 0 deadlocks** | **0 deadlocks** |

---

## 4. Architecture Trade-Offs & Strategic Recommendation for `rifty`

### Option 1: Keep Node Worker + Replace `isolated-vm` with Custom C++ V8 Addon (`v8_direct.node`)
- **Pros:**
  - Tiny binary (`~170 KB` `.node` per platform/Node ABI); zero extra V8 download/bundle; compiles in 2 seconds with `g++`.
  - Immediately unlocks: **V8 Startup Snapshot** (41 ms → 26 ms), **400× faster native bridge**, **450× faster CoW `memfd` templates** (0 extra RAM for 84 MiB template!), **100% unhandled rejection fidelity + 0% GC loss**, **zero Wasm Code GC deadlock**, **4.3× lower OOM overshoot**, and **synchronous `Dispose` + `malloc_trim(0)`**.
- **Cons:**
  - Still pays Node.js worker spawn (~100 ms) and idle RSS (~74 MiB).
  - Locked to Node's V8 ABI (rebuilds per Node major version) AND Node's build flags (`v8_enable_pointer_compression = 0` → 2× larger JS object pointers).

### Option 2: Standalone Native Rust V8 Worker Binary (`rifty-v8-worker` via `v8` crate, `ptrcomp=ON`) — **RECOMMENDED LONG-TERM DIRECTION**
- **Pros:**
  - **20× faster cold start** (**24 ms** vs 486 ms!) via prebuilt on-disk V8 snapshot + zero Node.js boot.
  - **4.4× less idle RAM** (**16.9 MiB** vs 73.9 MiB), **3×–4× higher isolate density** (**~7.5 MiB/isolate** marginal; **16 concurrent in 188 MiB**!), **2.1× less RAM on heavy JS object graphs** (pointer compression!).
  - **7.1 ms warm `runCode`** with **100% Fresh V8 Isolate per call** (using a 1–2 slot pre-warmed spare isolate pool, costing only ~15 MiB total!).
  - **Decoupled from Node.js version & ABI**: works from ANY Node version (or Python/Go/Rust host!) via the existing stdin + fd 3 binary protocol! Zero `--no-node-snapshot` flag, zero `--no-minor-gc-task`, zero `--no-wasm-code-gc`, zero `RELEASE_WAIT_MS = 100` hack!
  - Prebuilt `librusty_v8_ptrcomp` binaries exist for Linux x64/arm64 and macOS arm64 (compile in ~15–30s; no compiling V8 from source).
- **Cons / Caveats to Engineer Carefully:**
  - Binary size: ~45–50 MB per platform (distributed as platform-optional npm packages like `@riftydev/isolate-worker-linux-x64`, same pattern as `esbuild` / `swc` / `oxc`).
  - **V8 Pointer Compression Cage Limit**: shared pointer-compression cage caps TOTAL V8 JS heap across all concurrent isolates inside ONE worker process at **4 GiB** (`ArrayBuffer`s / Wasm / `memfd` templates live outside the cage). At 256 MiB/isolate, 1 worker cleanly hosts 8–12 isolates (or use `v8_enable_multi_cage` if ever needed); sharding across worker processes already fits `rifty`'s pool design!
  - **V8 Sandbox (`v8_enable_sandbox`) vs CoW `memfd`**: `memfd` `MAP_PRIVATE` zero-copy `ArrayBuffer` works when `v8_enable_sandbox = false` (which is true in both Node 24 and `v8` crate `v8_enable_pointer_compression`!). If V8 Sandbox is ever enabled, template zero-copy moves to a tiny C++/Rust read-only host op (`templateRead(offset, len)`) — still 0 full-copy RAM!
  - **Context Snapshot Mode (`4.94 ms`)**: Only appropriate when multiple runs share a trust boundary (e.g., same user/agent sandbox turns — `isolate-host-sandbox-live-isolate-per-turn`!); for untrusted multi-tenant calls, **Fresh Isolate + Prewarmed Snapshot (+ Spare Pool = 7.09 ms)** keeps full V8 isolate isolation!

### Quick Wins That Even Help `rifty` Immediately (Before Any Runtime Rewrite)
1. **Make `cjs-module-lexer` `initSync()` lazy** inside `packages/isolate-guest` (saves compiling a Wasm module on every `runCode()` that doesn't lex CJS exports, and unblocks V8 Startup Snapshots).
2. **Enable `minifyWhitespace: true, minifySyntax: true`** (preserving all identifier/function names) in `packages/isolate-guest/scripts/build-guest.mjs`: shrinks `guest.js` from **8.41 MB → 5.74 MB (−32%)**, lowering isolate heap floor & snapshot size with zero stack-trace fidelity loss.
3. **Defer the 2 top-level `WebAssembly.*` primordial captures** (`ada.ts`, `zlib-engine`) into `setUp()` (still before guest code runs) so `guest.js` becomes 100% V8 Startup Snapshot ready.

---

## 5. Files & Reproduction

All experimental code lives cleanly under `experiments/v8-direct/`:
- `cpp-addon/v8_direct.cc` + `cpp-addon/build.sh` — Prototype 1 (C++ Direct-V8 Node addon)
- `rust-worker/Cargo.toml` + `rust-worker/src/main.rs` — Prototype 2 (Standalone Rust V8 worker, `ptrcomp` ON/OFF)
- `bench/baseline-ivm.mjs` — Local `isolated-vm` phase/op baseline
- `bench/bench-cpp-direct.mjs` — Prototype 1 benchmark
- `bench/test-snapshot-variants.mjs` — `kKeep` vs `kClear` & boot vs prewarmed snapshot comparison
- `bench/e2e-compare.mjs` — Node consumer → Rust worker end-to-end IPC benchmark
- `bench/suite.mjs` — Full zero-noise head-to-head + hostile-guest suite (executed on `boat` VM `bx_nh4zzvne`, 5m 29s, cost `$0.0033`, deleted after run)

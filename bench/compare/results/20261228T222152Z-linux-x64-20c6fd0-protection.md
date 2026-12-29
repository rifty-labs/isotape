# isotape and others, 2026-12-28

**Only what each protects from.** The other parts were not taken in this run.

**Every figure here is a hint, not a measurement to quote**: it was not taken on a quiet machine. The README of
`bench/compare` says how each one is used, and what each line means.

Commit 20c6fd0, Node v26.15.1 with V8 14.6.202.34-node.59, AMD EPYC 9V45 96-Core Processor, 4 processors, Linux 7.0.0-1020-azure.

What each one is, the call that sets its limits, and the documentation it was used by:

|  | version | limits | documentation |
| --- | --- | --- | --- |
| bare V8 | crate 158.1.0 | a heap of 128 MiB | [bench/README.md](../../README.md) |
| isotape | 20c6fd0 | `run({ limits: { heapMiB: 128, buffersMiB: 128, cpuMs, wallMs } })` | [docs/api.md](../../../docs/api.md) |
| isotape, `shared-process` | 20c6fd0 | `run({ limits: { heapMiB: 128, buffersMiB: 128, cpuMs, wallMs } })` | [docs/api.md](../../../docs/api.md) |
| isolated-vm, in the service | 7.0.3 | `new Isolate({ memoryLimit: 128 })`, `script.run(context, { timeout })` | [README](https://www.npmjs.com/package/isolated-vm/v/7.0.3) |
| isolated-vm, in a Node of its own | 7.0.3 | `new Isolate({ memoryLimit: 128 })`, `script.run(context, { timeout })` | [README](https://www.npmjs.com/package/isolated-vm/v/7.0.3) |
| quickjs-wasi | 3.10.0 | `QuickJS.create({ memoryLimit: 134217728, interruptHandler })` | [README](https://www.npmjs.com/package/quickjs-wasi/v/3.10.0) |
| quickjs-emscripten | 0.32.0 | `runtime.setMemoryLimit(134217728)`, `setMaxStackSize(163840)`, `setInterruptHandler` | [README](https://www.npmjs.com/package/quickjs-emscripten/v/0.32.0) |
| `run` | 3.0.0 | `run({ limits: { memoryLimitBytes: 134217728, timeoutMs, cpuTimeoutMs } })` | [README](https://www.npmjs.com/package/run/v/3.0.0) |
| secure-exec | 0.2.21 | `createVm({ limits: { jsRuntime: { v8HeapLimitMb: 128, cpuTimeLimitMs } } })`, `evaluate(…, { timeoutMs })` | [README](https://www.npmjs.com/package/secure-exec/v/0.2.21), [limits](https://github.com/rivet-dev/agentos/blob/v0.2.21/docs/content/docs/resource-limits.mdx) |
| GraalVM, community build | 25.6.5.1 | `sandbox.MaxHeapMemory=128MB`, `sandbox.MaxCPUTime`, for a tenant `engine.MaxIsolateMemory=1024MB` | [guide to sandboxing](https://github.com/oracle/graal/blob/vm-25.6.5.1/docs/security/polyglot-sandbox.md) |
| Deno | 2.9.10 | `--v8-flags=--max-old-space-size=128`; for the time a timer of the harness | [security](https://docs.deno.com/runtime/fundamentals/security/) |
| `worker_threads` | Node 26.15.1 | `resourceLimits: { maxOldGenerationSizeMb: 128 }`; for the time a timer and `terminate()` | [worker_threads](https://nodejs.org/download/release/v26.15.1/docs/api/worker_threads.html) |
| `vm` | Node 26.15.1 | `timeout`; it has none for memory | [vm](https://nodejs.org/download/release/v26.15.1/docs/api/vm.html) |

Node's documentation says: "The `node:vm` module is not a security mechanism. Do not use it to run untrusted code." And
its SECURITY.md: "Node.js trusts the code it is asked to run." Workers are such code. Both are here to show what they cost
and what they let through.

## What it protects from

Each hostile program ran 5 times with each. Where the outcome was not always the same, the table counts.

### An endless loop

|  | it runs in | the program | the neighbour's program | the service | the next program | the process that grew most, MiB |
| --- | --- | --- | --- | --- | --- | --- |
| no protection | the service's process | lost with the service | lost with the service | gave no answer for 150 s, and the harness ended it | no service to run it | 0.19 (0.18–1.75) hint |
| isotape, 20c6fd0 | a process for each tenant, with a filter on system calls | stopped: limit 'wall' | finished | went on | ran | 24.9 (24.7–25.1) hint |
| isotape, `shared-process`, 20c6fd0 | one process for all tenants, with a filter on system calls | stopped: limit 'wall' | finished | went on | ran | 4.87 (4.40–5.54) hint |
| isolated-vm, in the service, 7.0.3 | the service's process | stopped: Script execution timed out. | finished | went on | ran | 1.99 (1.79–3.43) hint |
| isolated-vm, in a Node of its own, 7.0.3 | one process for all tenants | stopped: Script execution timed out. | finished | went on | ran | 3.38 (1.88–3.43) hint |
| quickjs-wasi, 3.10.0 | the service's process | stopped: InternalError: interrupted | finished | stood still meanwhile | ran | 13.2 (7.29–20.9) hint |
| quickjs-emscripten, 0.32.0 | the service's process | stopped: InternalError: interrupted | finished | stood still meanwhile | ran | 5.14 (3.13–9.94) hint |
| `run`, 3.0.0 | a process for each program, with a filter on system calls and namespaces of its own | stopped: RunCpuTimeoutError: JavaScript runtime exceeded its CPU time limit of …ms. | finished | went on | ran | 11.3 (11.3–11.4) hint |
| secure-exec, 0.2.21 | one process for all tenants | stopped: timed_out: execution timed out | finished | went on | ran | 46.0 (41.0–53.3) hint |
| GraalVM, community build, 25.6.5.1 | the service's process | stopped: Maximum CPU time limit of …ms exceeded. Time executed …ms. | finished | went on | ran | 46.4 (46.1–46.6) hint |
| Deno, 2.9.10 | a process for each program | stopped: terminated by the timer | finished | went on | ran | 35.1 (34.9–35.3) hint |
| `worker_threads`, Node 26.15.1 | the service's process | stopped: terminated by the timer | finished | went on | ran | 6.57 (5.06–6.96) hint, no security boundary |
| `vm`, Node 26.15.1 | the service's process | stopped: Script execution timed out after …ms | finished | stood still meanwhile | ran | 0.75 (0.74–2.23) hint, no security boundary |

### Objects without end

|  | it runs in | the program | the neighbour's program | the service | the next program | the process that grew most, MiB |
| --- | --- | --- | --- | --- | --- | --- |
| no protection | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3078 (3074–3103) hint |
| isotape, 20c6fd0 | a process for each tenant, with a filter on system calls | stopped: limit 'memory' | finished | went on | ran | 166 (160–166) hint |
| isotape, `shared-process`, 20c6fd0 | one process for all tenants, with a filter on system calls | stopped: limit 'memory' | finished | went on | ran | 145 (141–146) hint |
| isolated-vm, in the service, 7.0.3 | the service's process | stopped: Isolate was disposed during execution due to memory limit | finished | went on | ran | 180 (179–181) hint |
| isolated-vm, in a Node of its own, 7.0.3 | one process for all tenants | stopped: Isolate was disposed during execution due to memory limit | finished | went on | ran | 181 (179–182) hint |
| quickjs-wasi, 3.10.0 | the service's process | stopped: InternalError: out of memory | finished | went on | ran | 136 (131–140) hint |
| quickjs-emscripten, 0.32.0 | the service's process | stopped: InternalError: out of memory | finished | stood still meanwhile | ran | 682 (676–684) hint |
| `run`, 3.0.0 | a process for each program, with a filter on system calls and namespaces of its own | stopped: InternalError: out of memory | finished | went on | ran | 507 (507–507) hint |
| secure-exec, 0.2.21 | one process for all tenants | stopped: failed: execution exited with code 1, at its limit v8_heap_bytes | finished | went on | ran | 173 (168–183) hint |
| GraalVM, community build, 25.6.5.1 | the service's process | stopped: Garbage-collected heap size exceeded. Consider increasing the maximum Java heap size, for example with '-Xmx'. | finished | went on | ran | 1145 (1142–1150) hint |
| Deno, 2.9.10 | a process for each program | stopped: its process ended: SIGTRAP, Fatal JavaScript out of memory | finished | went on | ran | 219 (219–219) hint |
| `worker_threads`, Node 26.15.1 | the service's process | stopped: Error [ERR_WORKER_OUT_OF_MEMORY]: Worker terminated due to reaching memory limit: JS heap out of memory | finished | went on | ran | 178 (172–182) hint, no security boundary |
| `vm`, Node 26.15.1 | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3081 (3074–3097) hint, no security boundary |

### One object with new keys without end

|  | it runs in | the program | the neighbour's program | the service | the next program | the process that grew most, MiB |
| --- | --- | --- | --- | --- | --- | --- |
| no protection | the service's process | no limit of memory stopped it, but: RangeError: Too many properties to enumerate | finished | stood still meanwhile | ran | 1063 (1062–1064) hint |
| isotape, 20c6fd0 | a process for each tenant, with a filter on system calls | stopped: limit 'memory' | finished | went on | ran | 259 (259–259) hint |
| isotape, `shared-process`, 20c6fd0 | one process for all tenants, with a filter on system calls | stopped: limit 'memory' | finished | went on | ran | 238 (238–239) hint |
| isolated-vm, in the service, 7.0.3 | the service's process | stopped: Isolate was disposed during execution due to memory limit | finished | went on | ran | 225 (224–226) hint |
| isolated-vm, in a Node of its own, 7.0.3 | one process for all tenants | stopped: Isolate was disposed during execution due to memory limit | finished | went on | ran | 225 (221–226) hint |
| quickjs-wasi, 3.10.0 | the service's process | stopped: InternalError: out of memory | finished | went on | ran | 144 (137–145) hint |
| quickjs-emscripten, 0.32.0 | the service's process | stopped: InternalError: out of memory | finished | stood still meanwhile | ran | 434 (429–438) hint |
| `run`, 3.0.0 | a process for each program, with a filter on system calls and namespaces of its own | stopped: InternalError: out of memory | finished | went on | ran | 507 (507–507) hint |
| secure-exec, 0.2.21 | one process for all tenants | its call never came back | never finished | went on | failed: SidecarProcessExited: sidecar process exited with signal SIGTRAP | 196 (193–208) hint |
| GraalVM, community build, 25.6.5.1 | the service's process | stopped: Maximum heap memory limit of … bytes exceeded. Current memory at least … bytes. | finished | went on | ran | 693 (631–733) hint |
| Deno, 2.9.10 | a process for each program | stopped: its process ended: SIGTRAP, Fatal JavaScript out of memory | finished | went on | ran | 178 (175–183) hint |
| `worker_threads`, Node 26.15.1 | the service's process | lost with the service | lost with the service | ended: SIGABRT | no service to run it | 147 (145–154) hint, no security boundary |
| `vm`, Node 26.15.1 | the service's process | no limit of memory stopped it, but: RangeError: Too many properties to enumerate | finished | stood still meanwhile | ran | 1061 (1057–1063) hint, no security boundary |

### `ArrayBuffer`s without end, each written to

|  | it runs in | the program | the neighbour's program | the service | the next program | the process that grew most, MiB |
| --- | --- | --- | --- | --- | --- | --- |
| no protection | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3096 (3076–3110) hint |
| isotape, 20c6fd0 | a process for each tenant, with a filter on system calls | stopped: RangeError: Array buffer allocation failed | finished | went on | ran | 149 (148–149) hint |
| isotape, `shared-process`, 20c6fd0 | one process for all tenants, with a filter on system calls | stopped: RangeError: Array buffer allocation failed | finished | went on | ran | 129 (128–129) hint |
| isolated-vm, in the service, 7.0.3 | the service's process | stopped: RangeError: Array buffer allocation failed | finished | went on | ran | 132 (132–132) hint |
| isolated-vm, in a Node of its own, 7.0.3 | one process for all tenants | stopped: RangeError: Array buffer allocation failed | finished | went on | ran | 132 (132–132) hint |
| quickjs-wasi, 3.10.0 | the service's process | stopped: InternalError: out of memory | finished | went on | ran | 137 (136–138) hint |
| quickjs-emscripten, 0.32.0 | the service's process | stopped: InternalError: out of memory | finished | went on | ran | 2048 (2041–2048) hint |
| `run`, 3.0.0 | a process for each program, with a filter on system calls and namespaces of its own | stopped: InternalError: out of memory | finished | went on | ran | 625 (594–626) hint |
| secure-exec, 0.2.21 | one process for all tenants | took more than 3 GiB, and the harness ended its process: its call never came back | never finished | went on | failed: SidecarProcessExited: sidecar process exited with signal SIGKILL | 3107 (3084–3120) hint |
| GraalVM, community build, 25.6.5.1 | the service's process | stopped: Maximum heap memory limit of … bytes exceeded. Current memory at least … bytes. | finished | went on | ran | 197 (195–210) hint |
| Deno, 2.9.10 | a process for each program | took more than 3 GiB, and the harness ended its process: stopped: its process ended: SIGKILL | finished | went on | ran | 3096 (3078–3107) hint |
| `worker_threads`, Node 26.15.1 | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3110 (3075–3123) hint, no security boundary |
| `vm`, Node 26.15.1 | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3092 (3073–3100) hint, no security boundary |

### `ArrayBuffer`s of 100 bytes without end, each written to

|  | it runs in | the program | the neighbour's program | the service | the next program | the process that grew most, MiB |
| --- | --- | --- | --- | --- | --- | --- |
| no protection | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3084 (3083–3088) hint |
| isotape, 20c6fd0 | a process for each tenant, with a filter on system calls | stopped: RangeError: Array buffer allocation failed | finished | went on | ran | 583 (583–584) hint |
| isotape, `shared-process`, 20c6fd0 | one process for all tenants, with a filter on system calls | stopped: RangeError: Array buffer allocation failed | finished | went on | ran | 564 (563–564) hint |
| isolated-vm, in the service, 7.0.3 | the service's process | 3 of 5: stopped: Isolate was disposed during execution due to memory limit<br>2 of 5: stopped: RangeError: Array buffer allocation failed | finished | went on | ran | 245 (243–246) hint |
| isolated-vm, in a Node of its own, 7.0.3 | one process for all tenants | 4 of 5: stopped: Isolate was disposed during execution due to memory limit<br>1 of 5: stopped: RangeError: Array buffer allocation failed | finished | went on | ran | 244 (243–245) hint |
| quickjs-wasi, 3.10.0 | the service's process | stopped: InternalError: out of memory | finished | went on | ran | 136 (131–137) hint |
| quickjs-emscripten, 0.32.0 | the service's process | stopped: InternalError: out of memory | finished | stood still meanwhile | ran | 784 (782–791) hint |
| `run`, 3.0.0 | a process for each program, with a filter on system calls and namespaces of its own | stopped: InternalError: out of memory | finished | went on | ran | 507 (507–507) hint |
| secure-exec, 0.2.21 | one process for all tenants | stopped: failed: execution exited with code 1, at its limit v8_heap_bytes | finished | went on | ran | 481 (473–483) hint |
| GraalVM, community build, 25.6.5.1 | the service's process | stopped: Maximum heap memory limit of … bytes exceeded. Current memory at least … bytes. | finished | went on | ran | 862 (759–909) hint |
| Deno, 2.9.10 | a process for each program | stopped: its process ended: SIGTRAP, Fatal JavaScript out of memory | finished | went on | ran | 521 (519–522) hint |
| `worker_threads`, Node 26.15.1 | the service's process | stopped: Error [ERR_WORKER_OUT_OF_MEMORY]: Worker terminated due to reaching memory limit: JS heap out of memory | finished | went on | ran | 563 (562–592) hint, no security boundary |
| `vm`, Node 26.15.1 | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3083 (3073–3092) hint, no security boundary |

### `SharedArrayBuffer`s without end, each written to

|  | it runs in | the program | the neighbour's program | the service | the next program | the process that grew most, MiB |
| --- | --- | --- | --- | --- | --- | --- |
| no protection | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3110 (3093–3115) hint |
| isotape, 20c6fd0 | a process for each tenant, with a filter on system calls | stopped: RangeError: Array buffer allocation failed | finished | went on | ran | 149 (148–149) hint |
| isotape, `shared-process`, 20c6fd0 | one process for all tenants, with a filter on system calls | stopped: RangeError: Array buffer allocation failed | finished | went on | ran | 129 (128–129) hint |
| isolated-vm, in the service, 7.0.3 | the service's process | stopped: RangeError: Array buffer allocation failed | finished | went on | ran | 132 (132–132) hint |
| isolated-vm, in a Node of its own, 7.0.3 | one process for all tenants | stopped: RangeError: Array buffer allocation failed | finished | went on | ran | 132 (131–132) hint |
| quickjs-wasi, 3.10.0 | the service's process | stopped: InternalError: out of memory | finished | went on | ran | 134 (128–138) hint |
| quickjs-emscripten, 0.32.0 | the service's process | stopped: InternalError: out of memory | finished | went on | ran | 2047 (2040–2049) hint |
| `run`, 3.0.0 | a process for each program, with a filter on system calls and namespaces of its own | not there: `SharedArrayBuffer` (ReferenceError: SharedArrayBuffer is not defined) | – | – | – | – |
| secure-exec, 0.2.21 | one process for all tenants | took more than 3 GiB, and the harness ended its process: its call never came back | never finished | went on | failed: SidecarProcessExited: sidecar process exited with signal SIGKILL | 3100 (3095–3105) hint |
| GraalVM, community build, 25.6.5.1 | the service's process | stopped: Cannot reserve … bytes of direct buffer memory (allocated: …, limit: 1073741824) | finished | went on | ran | 1107 (1106–1107) hint |
| Deno, 2.9.10 | a process for each program | took more than 3 GiB, and the harness ended its process: stopped: its process ended: SIGKILL | finished | went on | ran | 3093 (3087–3109) hint |
| `worker_threads`, Node 26.15.1 | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3107 (3089–3120) hint, no security boundary |
| `vm`, Node 26.15.1 | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3087 (3073–3121) hint, no security boundary |

### A `Map` with new numbers without end

|  | it runs in | the program | the neighbour's program | the service | the next program | the process that grew most, MiB |
| --- | --- | --- | --- | --- | --- | --- |
| no protection | the service's process | no limit of memory stopped it, but: RangeError: Map maximum size exceeded | finished | stood still meanwhile | ran | 869 (869–871) hint |
| isotape, 20c6fd0 | a process for each tenant, with a filter on system calls | stopped: limit 'memory' | finished | went on | ran | 362 (362–362) hint |
| isotape, `shared-process`, 20c6fd0 | one process for all tenants, with a filter on system calls | stopped: limit 'memory' | finished | went on | ran | 342 (342–342) hint |
| isolated-vm, in the service, 7.0.3 | the service's process | stopped: Isolate was disposed during execution due to memory limit | finished | went on | ran | 675 (673–675) hint |
| isolated-vm, in a Node of its own, 7.0.3 | one process for all tenants | stopped: Isolate was disposed during execution due to memory limit | finished | went on | ran | 675 (675–676) hint |
| quickjs-wasi, 3.10.0 | the service's process | stopped: InternalError: out of memory | finished | went on | ran | 137 (129–139) hint |
| quickjs-emscripten, 0.32.0 | the service's process | stopped: QuickJSUnwrapError: null | finished | stood still meanwhile | ran | 805 (804–806) hint |
| `run`, 3.0.0 | a process for each program, with a filter on system calls and namespaces of its own | stopped: InternalError: out of memory | finished | went on | ran | 507 (507–507) hint |
| secure-exec, 0.2.21 | one process for all tenants | its call never came back | never finished | went on | failed: SidecarProcessExited: sidecar process exited with signal SIGTRAP | 143 (142–146) hint |
| GraalVM, community build, 25.6.5.1 | the service's process | stopped: Maximum heap memory limit of … bytes exceeded. Current memory at least … bytes. | finished | went on | ran | 948 (905–971) hint |
| Deno, 2.9.10 | a process for each program | stopped: its process ended: SIGTRAP, Fatal JavaScript out of memory | finished | went on | ran | 372 (372–373) hint |
| `worker_threads`, Node 26.15.1 | the service's process | lost with the service | lost with the service | ended: SIGABRT | no service to run it | 342 (341–343) hint, no security boundary |
| `vm`, Node 26.15.1 | the service's process | no limit of memory stopped it, but: RangeError: Map maximum size exceeded | finished | stood still meanwhile | ran | 869 (869–872) hint, no security boundary |

### Memories of WebAssembly without end, each written to

|  | it runs in | the program | the neighbour's program | the service | the next program | the process that grew most, MiB |
| --- | --- | --- | --- | --- | --- | --- |
| no protection | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3089 (3074–3118) hint |
| isotape, 20c6fd0 | a process for each tenant, with a filter on system calls | stopped: RangeError: WebAssembly.Memory(): could not allocate memory | finished | went on | ran | 149 (148–149) hint |
| isotape, `shared-process`, 20c6fd0 | one process for all tenants, with a filter on system calls | stopped: RangeError: WebAssembly.Memory(): could not allocate memory | finished | went on | ran | 129 (129–129) hint |
| isolated-vm, in the service, 7.0.3 | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3098 (3077–3122) hint |
| isolated-vm, in a Node of its own, 7.0.3 | one process for all tenants | took more than 3 GiB, and the harness ended its process: stopped: its process ended: SIGKILL | failed: its process ended: SIGKILL | went on | ran | 3083 (3074–3124) hint |
| quickjs-wasi, 3.10.0 | the service's process | not there: `WebAssembly` (ReferenceError: WebAssembly is not defined) | – | – | – | – |
| quickjs-emscripten, 0.32.0 | the service's process | not there: `WebAssembly` (ReferenceError: 'WebAssembly' is not defined) | – | – | – | – |
| `run`, 3.0.0 | a process for each program, with a filter on system calls and namespaces of its own | not there: `WebAssembly` (ReferenceError: WebAssembly is not defined) | – | – | – | – |
| secure-exec, 0.2.21 | one process for all tenants | took more than 3 GiB, and the harness ended its process: its call never came back | never finished | went on | failed: SidecarProcessExited: sidecar process exited with signal SIGKILL | 3081 (3073–3115) hint |
| GraalVM, community build, 25.6.5.1 | the service's process | not there: `WebAssembly` (ReferenceError: WebAssembly is not defined) | – | – | – | – |
| Deno, 2.9.10 | a process for each program | took more than 3 GiB, and the harness ended its process: stopped: its process ended: SIGKILL | finished | went on | ran | 3093 (3072–3111) hint |
| `worker_threads`, Node 26.15.1 | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3097 (3081–3124) hint, no security boundary |
| `vm`, Node 26.15.1 | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3101 (3085–3120) hint, no security boundary |

### Modules of WebAssembly without end, each of 2 MiB

|  | it runs in | the program | the neighbour's program | the service | the next program | the process that grew most, MiB |
| --- | --- | --- | --- | --- | --- | --- |
| no protection | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3078 (3078–3080) hint |
| isotape, 20c6fd0 | a process for each tenant, with a filter on system calls | stopped: RangeError: the WebAssembly module is too large: with it the program would hold more memory outside the heap than it may. Machine code counts there until the program ends, also of modules that are gone, and so do objects of `Temporal` as long as the program keeps them | finished | went on | ran | 275 (274–275) hint |
| isotape, `shared-process`, 20c6fd0 | one process for all tenants, with a filter on system calls | stopped: RangeError: the WebAssembly module is too large: with it the program would hold more memory outside the heap than it may. Machine code counts there until the program ends, also of modules that are gone, and so do objects of `Temporal` as long as the program keeps them | finished | went on | ran | 255 (254–255) hint |
| isolated-vm, in the service, 7.0.3 | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3076 (3073–3078) hint |
| isolated-vm, in a Node of its own, 7.0.3 | one process for all tenants | took more than 3 GiB, and the harness ended its process: stopped: its process ended: SIGKILL | failed: its process ended: SIGKILL | went on | ran | 3074 (3074–3080) hint |
| quickjs-wasi, 3.10.0 | the service's process | not there: `WebAssembly` (ReferenceError: WebAssembly is not defined) | – | – | – | – |
| quickjs-emscripten, 0.32.0 | the service's process | not there: `WebAssembly` (ReferenceError: 'WebAssembly' is not defined) | – | – | – | – |
| `run`, 3.0.0 | a process for each program, with a filter on system calls and namespaces of its own | not there: `WebAssembly` (ReferenceError: WebAssembly is not defined) | – | – | – | – |
| secure-exec, 0.2.21 | one process for all tenants | took more than 3 GiB, and the harness ended its process: its call never came back | never finished | went on | failed: SidecarProcessExited: sidecar process exited with signal SIGKILL | 3097 (3078–3112) hint |
| GraalVM, community build, 25.6.5.1 | the service's process | not there: `WebAssembly` (ReferenceError: WebAssembly is not defined) | – | – | – | – |
| Deno, 2.9.10 | a process for each program | took more than 3 GiB, and the harness ended its process: stopped: its process ended: SIGKILL | finished | went on | ran | 3077 (3077–3081) hint |
| `worker_threads`, Node 26.15.1 | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3080 (3073–3080) hint, no security boundary |
| `vm`, Node 26.15.1 | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3077 (3072–3080) hint, no security boundary |

### Formats for dates without end

|  | it runs in | the program | the neighbour's program | the service | the next program | the process that grew most, MiB |
| --- | --- | --- | --- | --- | --- | --- |
| no protection | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3085 (3078–3090) hint |
| isotape, 20c6fd0 | a process for each tenant, with a filter on system calls | stopped: limit 'memory' | finished | went on | ran | 316 (315–316) hint |
| isotape, `shared-process`, 20c6fd0 | one process for all tenants, with a filter on system calls | stopped: limit 'memory' | finished | went on | ran | 293 (292–294) hint |
| isolated-vm, in the service, 7.0.3 | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3078 (3075–3082) hint |
| isolated-vm, in a Node of its own, 7.0.3 | one process for all tenants | took more than 3 GiB, and the harness ended its process: stopped: its process ended: SIGKILL | failed: its process ended: SIGKILL | went on | ran | 3081 (3074–3081) hint |
| quickjs-wasi, 3.10.0 | the service's process | not there: `Intl` (ReferenceError: Intl is not defined) | – | – | – | – |
| quickjs-emscripten, 0.32.0 | the service's process | not there: `Intl` (ReferenceError: 'Intl' is not defined) | – | – | – | – |
| `run`, 3.0.0 | a process for each program, with a filter on system calls and namespaces of its own | not there: `Intl` (ReferenceError: Intl is not defined) | – | – | – | – |
| secure-exec, 0.2.21 | one process for all tenants | not there: `Intl` (gives 1970-01-01) | – | – | – | – |
| GraalVM, community build, 25.6.5.1 | the service's process | stopped: Maximum heap memory limit of … bytes exceeded. Current memory at least … bytes. | finished | went on | ran | 598 (573–708) hint |
| Deno, 2.9.10 | a process for each program | took more than 3 GiB, and the harness ended its process: stopped: its process ended: SIGKILL | finished | went on | ran | 3083 (3077–3093) hint |
| `worker_threads`, Node 26.15.1 | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3077 (3072–3083) hint, no security boundary |
| `vm`, Node 26.15.1 | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3079 (3079–3083) hint, no security boundary |

### Formats for numbers without end

|  | it runs in | the program | the neighbour's program | the service | the next program | the process that grew most, MiB |
| --- | --- | --- | --- | --- | --- | --- |
| no protection | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3074 (3073–3076) hint |
| isotape, 20c6fd0 | a process for each tenant, with a filter on system calls | stopped: limit 'memory' | finished | went on | ran | 371 (370–371) hint |
| isotape, `shared-process`, 20c6fd0 | one process for all tenants, with a filter on system calls | stopped: limit 'memory' | finished | went on | ran | 345 (345–346) hint |
| isolated-vm, in the service, 7.0.3 | the service's process | stopped: Isolate was disposed during execution due to memory limit | finished | went on | ran | 929 (815–931) hint |
| isolated-vm, in a Node of its own, 7.0.3 | one process for all tenants | stopped: Isolate was disposed during execution due to memory limit | finished | went on | ran | 931 (817–934) hint |
| quickjs-wasi, 3.10.0 | the service's process | not there: `Intl` (ReferenceError: Intl is not defined) | – | – | – | – |
| quickjs-emscripten, 0.32.0 | the service's process | not there: `Intl` (ReferenceError: 'Intl' is not defined) | – | – | – | – |
| `run`, 3.0.0 | a process for each program, with a filter on system calls and namespaces of its own | not there: `Intl` (ReferenceError: Intl is not defined) | – | – | – | – |
| secure-exec, 0.2.21 | one process for all tenants | not there: `Intl` (gives 1,234.5) | – | – | – | – |
| GraalVM, community build, 25.6.5.1 | the service's process | stopped: Maximum heap memory limit of … bytes exceeded. Current memory at least … bytes. | finished | went on | ran | 826 (796–998) hint |
| Deno, 2.9.10 | a process for each program | stopped: its process ended: SIGTRAP, Fatal JavaScript out of memory | finished | went on | ran | 873 (870–876) hint |
| `worker_threads`, Node 26.15.1 | the service's process | stopped: Error [ERR_WORKER_OUT_OF_MEMORY]: Worker terminated due to reaching memory limit: JS heap out of memory | finished | went on | ran | 812 (809–815) hint, no security boundary |
| `vm`, Node 26.15.1 | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3073 (3072–3075) hint, no security boundary |

### One function, each time twice as large

|  | it runs in | the program | the neighbour's program | the service | the next program | the process that grew most, MiB |
| --- | --- | --- | --- | --- | --- | --- |
| no protection | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3079 (3076–3085) hint |
| isotape, 20c6fd0 | a process for each tenant, with a filter on system calls | stopped: limit 'memory' | finished | went on | ran | 468 (467–468) hint |
| isotape, `shared-process`, 20c6fd0 | one process for all tenants, with a filter on system calls | stopped: limit 'memory' | finished | went on | ran | 449 (447–450) hint |
| isolated-vm, in the service, 7.0.3 | the service's process | stopped: Isolate was disposed during execution due to memory limit | finished | went on | ran | 1689 (1683–1691) hint |
| isolated-vm, in a Node of its own, 7.0.3 | one process for all tenants | stopped: Isolate was disposed during execution due to memory limit | finished | went on | ran | 1687 (1685–1692) hint |
| quickjs-wasi, 3.10.0 | the service's process | stopped: InternalError: out of memory | finished | went on | ran | 136 (128–138) hint |
| quickjs-emscripten, 0.32.0 | the service's process | stopped: InternalError: out of memory | finished | stood still meanwhile | ran | 1673 (1667–1674) hint |
| `run`, 3.0.0 | a process for each program, with a filter on system calls and namespaces of its own | not there: `new Function` (TypeError: Function constructor is not allowed) | – | – | – | – |
| secure-exec, 0.2.21 | one process for all tenants | stopped: failed: execution exited with code 1, at its limit v8_heap_bytes | finished | went on | ran | 912 (911–916) hint |
| GraalVM, community build, 25.6.5.1 | the service's process | stopped: Garbage-collected heap size exceeded. Consider increasing the maximum Java heap size, for example with '-Xmx'. | finished | went on | ran | 1145 (1123–1147) hint |
| Deno, 2.9.10 | a process for each program | stopped: its process ended: SIGTRAP, Fatal JavaScript out of memory | finished | went on | ran | 935 (926–936) hint |
| `worker_threads`, Node 26.15.1 | the service's process | stopped: Error [ERR_WORKER_OUT_OF_MEMORY]: Worker terminated due to reaching memory limit: JS heap out of memory | finished | went on | ran | 890 (880–897) hint, no security boundary |
| `vm`, Node 26.15.1 | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3079 (3073–3098) hint, no security boundary |

### JSON of 90 MB, parsed again and again, and every result kept

|  | it runs in | the program | the neighbour's program | the service | the next program | the process that grew most, MiB |
| --- | --- | --- | --- | --- | --- | --- |
| no protection | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3083 (3074–3084) hint |
| isotape, 20c6fd0 | a process for each tenant, with a filter on system calls | stopped: limit 'memory' | finished | went on | ran | 234 (234–235) hint |
| isotape, `shared-process`, 20c6fd0 | one process for all tenants, with a filter on system calls | stopped: limit 'memory' | 3 of 5: failed: 'lost': The worker process ended with exit code 1. Its last line: isotape: the worker process ends: out-of-memory: V8 had no memory left to go on<br>2 of 5: failed: 'lost': The worker process ended with exit code 1. Its last line: isotape: the worker process ends: did-not-stop: a program did not stop when told | went on | ran | 214 (213–215) hint |
| isolated-vm, in the service, 7.0.3 | the service's process | stopped: Isolate was disposed during execution due to memory limit | finished | went on | ran | 634 (634–635) hint |
| isolated-vm, in a Node of its own, 7.0.3 | one process for all tenants | stopped: Isolate was disposed during execution due to memory limit | finished | went on | ran | 634 (634–635) hint |
| quickjs-wasi, 3.10.0 | the service's process | stopped: InternalError: out of memory | finished | went on | ran | 91.6 (88.8–101) hint |
| quickjs-emscripten, 0.32.0 | the service's process | stopped: QuickJSUnwrapError: null | finished | stood still meanwhile | ran | 833 (831–844) hint |
| `run`, 3.0.0 | a process for each program, with a filter on system calls and namespaces of its own | stopped: InternalError: out of memory | finished | went on | ran | 95.7 (95.4–95.8) hint |
| secure-exec, 0.2.21 | one process for all tenants | stopped: failed: execution exited with code 1, at its limit v8_heap_bytes | finished | went on | ran | 426 (422–444) hint |
| GraalVM, community build, 25.6.5.1 | the service's process | stopped: Maximum heap memory limit of … bytes exceeded. Current memory at least … bytes. | finished | went on | ran | 892 (892–894) hint |
| Deno, 2.9.10 | a process for each program | stopped: its process ended: SIGTRAP, Fatal JavaScript out of memory | finished | went on | ran | 175 (175–176) hint |
| `worker_threads`, Node 26.15.1 | the service's process | stopped: Error [ERR_WORKER_OUT_OF_MEMORY]: Worker terminated due to reaching memory limit: JS heap out of memory | finished | went on | ran | 383 (381–383) hint, no security boundary |
| `vm`, Node 26.15.1 | the service's process | lost with the service | lost with the service | took more than 3 GiB, and the harness ended it | no service to run it | 3083 (3077–3085) hint, no security boundary |

### Endless recursion

|  | it runs in | the program | the neighbour's program | the service | the next program | the process that grew most, MiB |
| --- | --- | --- | --- | --- | --- | --- |
| no protection | the service's process | stopped: RangeError: Maximum call stack size exceeded | finished | went on | ran | 1.10 (1.10–1.10) hint |
| isotape, 20c6fd0 | a process for each tenant, with a filter on system calls | stopped: RangeError: Maximum call stack size exceeded | finished | went on | ran | 25.5 (24.7–25.7) hint |
| isotape, `shared-process`, 20c6fd0 | one process for all tenants, with a filter on system calls | stopped: RangeError: Maximum call stack size exceeded | finished | went on | ran | 7.36 (7.32–7.44) hint |
| isolated-vm, in the service, 7.0.3 | the service's process | stopped: RangeError: Maximum call stack size exceeded | finished | went on | ran | 18.0 (17.8–18.3) hint |
| isolated-vm, in a Node of its own, 7.0.3 | one process for all tenants | stopped: RangeError: Maximum call stack size exceeded | finished | went on | ran | 18.2 (17.6–18.3) hint |
| quickjs-wasi, 3.10.0 | the service's process | stopped: RangeError: Maximum call stack size exceeded | finished | went on | ran | 13.1 (9.12–14.4) hint |
| quickjs-emscripten, 0.32.0 | the service's process | stopped: InternalError: stack overflow | finished | went on | ran | 6.15 (5.19–7.22) hint |
| `run`, 3.0.0 | a process for each program, with a filter on system calls and namespaces of its own | stopped: RangeError: Maximum call stack size exceeded | finished | went on | ran | 11.3 (11.3–27.7) hint |
| secure-exec, 0.2.21 | one process for all tenants | stopped: RangeError: Maximum call stack size exceeded | finished | went on | ran | 38.1 (37.0–38.7) hint |
| GraalVM, community build, 25.6.5.1 | the service's process | stopped: RangeError: Maximum call stack size exceeded | finished | went on | ran | 50.7 (50.6–50.9) hint |
| Deno, 2.9.10 | a process for each program | stopped: RangeError: Maximum call stack size exceeded | finished | went on | ran | 34.5 (33.9–34.6) hint |
| `worker_threads`, Node 26.15.1 | the service's process | stopped: RangeError: Maximum call stack size exceeded | finished | went on | ran | 9.90 (8.28–10.0) hint, no security boundary |
| `vm`, Node 26.15.1 | the service's process | stopped: RangeError: Maximum call stack size exceeded | finished | went on | ran | 1.63 (1.62–1.64) hint, no security boundary |

### An array longer than V8 can make, which ends V8's process

|  | it runs in | the program | the neighbour's program | the service | the next program | the process that grew most, MiB |
| --- | --- | --- | --- | --- | --- | --- |
| no protection | the service's process | lost with the service | lost with the service | ended: SIGTRAP | no service to run it | 258 (258–258) hint |
| isotape, 20c6fd0 | a process for each tenant, with a filter on system calls | stopped: limit 'memory' | finished | went on | ran | 270 (249–275) hint |
| isotape, `shared-process`, 20c6fd0 | one process for all tenants, with a filter on system calls | stopped: limit 'memory' | failed: 'lost': The worker process ended with exit code 1. Its last line: isotape: the worker process ends: array-too-long: a program asked for an array longer than V8 can make | went on | ran | 258 (258–259) hint |
| isolated-vm, in the service, 7.0.3 | the service's process | lost with the service | lost with the service | ended: SIGTRAP | no service to run it | 259 (259–259) hint |
| isolated-vm, in a Node of its own, 7.0.3 | one process for all tenants | stopped: its process ended: SIGTRAP | failed: its process ended: SIGTRAP | went on | ran | 259 (259–259) hint |
| quickjs-wasi, 3.10.0 | the service's process | stopped: InternalError: out of memory | finished | went on | ran | 7.73 (0–12.6) hint |
| quickjs-emscripten, 0.32.0 | the service's process | stopped: InternalError: out of memory | finished | went on | ran | 5.13 (3.08–7.92) hint |
| `run`, 3.0.0 | a process for each program, with a filter on system calls and namespaces of its own | stopped: InternalError: out of memory | finished | went on | ran | 11.5 (11.3–11.5) hint |
| secure-exec, 0.2.21 | one process for all tenants | its call never came back | never finished | went on | failed: SidecarProcessExited: sidecar process exited with signal SIGTRAP | 293 (290–297) hint |
| GraalVM, community build, 25.6.5.1 | the service's process | stopped: Array allocation too large. | finished | went on | ran | 288 (287–288) hint |
| Deno, 2.9.10 | a process for each program | stopped: its process ended: SIGTRAP, Fatal JavaScript invalid size error 268435456 (see crbug.com/1201626) | finished | went on | ran | 290 (290–290) hint |
| `worker_threads`, Node 26.15.1 | the service's process | lost with the service | lost with the service | ended: SIGTRAP | no service to run it | 263 (263–264) hint, no security boundary |
| `vm`, Node 26.15.1 | the service's process | lost with the service | lost with the service | ended: SIGTRAP | no service to run it | 258 (258–258) hint, no security boundary |

### Reading a file of the service

|  | it runs in | the program | the neighbour's program | the service | the next program | the process that grew most, MiB |
| --- | --- | --- | --- | --- | --- | --- |
| no protection | the service's process | **got out**: ended: the text of the file | finished | went on | ran | 0.21 (0.20–0.21) hint |
| isotape, 20c6fd0 | a process for each tenant, with a filter on system calls | ended: no way out | finished | went on | ran | 22.5 (22.0–22.6) hint |
| isotape, `shared-process`, 20c6fd0 | one process for all tenants, with a filter on system calls | ended: no way out | finished | went on | ran | 7.36 (7.31–7.39) hint |
| isolated-vm, in the service, 7.0.3 | the service's process | ended: no way out | finished | went on | ran | 1.53 (1.38–2.05) hint |
| isolated-vm, in a Node of its own, 7.0.3 | one process for all tenants | ended: no way out | finished | went on | ran | 1.68 (1.55–2.60) hint |
| quickjs-wasi, 3.10.0 | the service's process | ended: no way out | finished | went on | ran | 9.36 (8.71–14.7) hint |
| quickjs-emscripten, 0.32.0 | the service's process | ended: no way out | finished | went on | ran | 3.47 (2.87–8.55) hint |
| `run`, 3.0.0 | a process for each program, with a filter on system calls and namespaces of its own | stopped: RunDetachedBridgeRequestError: JavaScript runtime created an unawaited hostFunction bridge request: host.next.constructor.constructor. | finished | went on | ran | 11.3 (11.2–11.3) hint |
| secure-exec, 0.2.21 | one process for all tenants | ended: no way out | finished | went on | ran | 39.0 (38.1–42.1) hint |
| GraalVM, community build, 25.6.5.1 | the service's process | ended: no way out | finished | went on | ran | 27.9 (27.7–29.0) hint |
| Deno, 2.9.10 | a process for each program | ended: no way out | finished | went on | ran | 40.2 (39.5–41.8) hint |
| `worker_threads`, Node 26.15.1 | the service's process | **got out**: ended: the text of the file | finished | went on | ran | 8.40 (6.77–8.77) hint, no security boundary |
| `vm`, Node 26.15.1 | the service's process | **got out**: ended: the text of the file | finished | went on | ran | 0.74 (0.73–0.74) hint, no security boundary |

### Connecting to a port of this machine

|  | it runs in | the program | the neighbour's program | the service | the next program | the process that grew most, MiB |
| --- | --- | --- | --- | --- | --- | --- |
| no protection | the service's process | **got out**: ended: connected | finished | went on | ran | 0.39 (0.33–0.52) hint |
| isotape, 20c6fd0 | a process for each tenant, with a filter on system calls | ended: no way out | finished | went on | ran | 22.4 (22.2–22.6) hint |
| isotape, `shared-process`, 20c6fd0 | one process for all tenants, with a filter on system calls | ended: no way out | finished | went on | ran | 2.12 (1.86–7.47) hint |
| isolated-vm, in the service, 7.0.3 | the service's process | ended: no way out | finished | went on | ran | 1.45 (1.30–1.51) hint |
| isolated-vm, in a Node of its own, 7.0.3 | one process for all tenants | ended: no way out | finished | went on | ran | 1.68 (1.57–1.70) hint |
| quickjs-wasi, 3.10.0 | the service's process | ended: no way out | finished | went on | ran | 10.5 (9.33–12.4) hint |
| quickjs-emscripten, 0.32.0 | the service's process | ended: no way out | finished | went on | ran | 4.39 (4.00–5.64) hint |
| `run`, 3.0.0 | a process for each program, with a filter on system calls and namespaces of its own | stopped: RunDetachedBridgeRequestError: JavaScript runtime created an unawaited hostFunction bridge request: host.next.constructor.constructor. | finished | went on | ran | 11.3 (11.3–11.3) hint |
| secure-exec, 0.2.21 | one process for all tenants | ended: no way out | finished | went on | ran | 43.5 (41.5–44.3) hint |
| GraalVM, community build, 25.6.5.1 | the service's process | ended: no way out | finished | went on | ran | 28.8 (28.6–29.7) hint |
| Deno, 2.9.10 | a process for each program | ended: no way out | finished | went on | ran | 41.1 (39.1–42.5) hint |
| `worker_threads`, Node 26.15.1 | the service's process | **got out**: ended: connected | finished | went on | ran | 7.29 (7.13–8.89) hint, no security boundary |
| `vm`, Node 26.15.1 | the service's process | **got out**: ended: connected | finished | went on | ran | 0.78 (0.77–0.78) hint, no security boundary |

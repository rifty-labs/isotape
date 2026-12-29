# compare: isotape and the others

You run other people's JavaScript in your service. What does each way to do that cost you, and what does it protect
you from? This harness gives every candidate the same programs and prints what they took in time and memory, and what
hostile programs did.

It is not part of the test suite, and nothing here is a dependency of isotape. [`bench/`](../README.md) measures
isotape against bare V8, and more exactly.

## The newest hints

[What each costs](results/20261229T013827Z-linux-x64-20c6fd0-cost.md),
[what each costs with a large environment and large bytes](results/20261229T001641Z-linux-x64-20c6fd0-large.md) and
[what each protects from](results/20261228T222152Z-linux-x64-20c6fd0-protection.md), all taken in one run in the night of
28 December 2026, with commit 20c6fd0a of [pull request 509](https://github.com/rifty-labs/isotape/pull/509). Its isotape
is that of eca7ec4f on `main`. The first came from a runner with an Intel Xeon Platinum 8370C, the second from one with an
AMD EPYC 9V74, the third from one with an AMD EPYC 9V45, each with 4 processors for the job.

**Every figure is a hint, not a measurement to quote.** They come from shared GitHub runners, each part from a machine
of its own, so figures of two parts do not compare. The harness does not look yet whether a machine is quiet. They are a
picture of one commit; others give other figures. `.github/workflows/compare.yml` takes new ones by hand.

**Not measured**: the memory of one waiting program of GraalVM. In all six starts its service used less memory with the
waiting programs than before them. So a difference of two readings does not say what such a program takes. The line with
the memory of the whole service has a figure for it. With the 9 MB of code there is none: in each start
the harness ended its service, because all its processes together took more than 8 GiB before the readings were done.

### Where isotape loses, and why

On these lines isotape, in one of its two columns or in both, is behind at least one other candidate. Where the ranges
of the starts overlap, that is said, or the difference is left out. `vm` is named, though it is no security boundary.
The reasons come from how isotape is built; this harness does not take them apart.

| Line | Behind | Why |
|---|---|---|
| The neighbour's program is lost, with `shared-process`: an array longer than V8 can make, and JSON of 90 MB parsed again and again | every candidate whose neighbour finished: with the array the three with QuickJS, GraalVM and Deno, with the JSON all but `vm` | The process ends over it, and it has the programs of all tenants. The neighbour's caller gets an error that says so. isotape's default has a process for each tenant, and there the neighbour finished |
| Work in the large environment | `vm` and GraalVM; with a pause of 1 ms also quickjs-wasi, by the average | V8 compiles a function when it is called for the first time, and what the setup has not called is compiled again in each program. Bare V8, from the same kind of state, takes about as long as isotape. [Call it once in the setup](../../docs/api.md#call-once-what-programs-will-use): then isotape took 26 ms instead of 47 with a pause of 100 ms. `vm` has 21 without such a call |
| Storing the environment, and the first program after that | the two together: with the large environment isolated-vm, `worker_threads` and `vm`; with the small one also quickjs-wasi, quickjs-emscripten and Deno, but not isolated-vm in a Node of its own | `prepare` runs the code and stores the whole state, and the first program waits until its tenant's process has it. It is done once for many programs |
| 64 MiB of ready bytes | `vm`, by the average. Keeping the bytes and the first program, the two together: isolated-vm in the service, `worker_threads`, quickjs-wasi, quickjs-emscripten and `vm`. The first program alone: isolated-vm, `worker_threads`, quickjs-emscripten and `vm` | Not taken apart. With isolated-vm, `worker_threads` and `vm` a program sees what others have written there |
| First program of a new tenant, by default | right after another new tenant: isolated-vm and `vm`, with the small program also quickjs-wasi, quickjs-emscripten and GraalVM, with the new text also `worker_threads`; 3 seconds apart: `vm`. There, with the new text, isolated-vm was ahead in all 6 starts, by 0.7 to 1 ms in the middle, though the ranges overlap | A tenant gets a process of its own. One stands ready; whoever comes before the next one does waits for a start. The service's event loop takes over the new process's pipes, so it is at work longer, too |
| The same with `shared-process` | `vm`, though with the small program the ranges overlap. With the new text, right after another new tenant, isolated-vm was ahead in 5 or 6 of 6 starts, which is within the spread | Not taken apart |
| From the start of the service's process to its first result | quickjs-wasi, quickjs-emscripten, Deno, `worker_threads` and `vm`. isolated-vm in the service and `run` were ahead in all 6 starts, though the ranges overlap | The service starts isotape's processes before the first program can run. How much of the time that is was not taken apart |
| More active tenants than `maxProcesses`: 100 tenants, 16 programs at once, by default | programs a second: all but `run`, secure-exec, Deno and `worker_threads` | Nearly every program waits until a process has started, and another has ended for it. Set `maxProcesses` to what your memory allows, or take `shared-process` |
| Many tenants, 16 programs at once | programs a second: quickjs-emscripten and `vm`; by default, with 64 tenants, GraalVM was ahead in 6 starts and quickjs-wasi in 5, within the spread. The time 99 of 100 stay within: quickjs-emscripten and `vm`, by default also isolated-vm and quickjs-wasi. With `shared-process` these two are ahead as well, in part within the spread | By default a process for each tenant, each with a V8 of its own. With `shared-process` not taken apart |
| Memory for each tenant | a program that waits: `vm`, quickjs-wasi and quickjs-emscripten, and by default isolated-vm; a tenant with nothing to run, by default: all but secure-exec and GraalVM. In the large environment a program that waits: `vm`, and by default isolated-vm and `worker_threads`; a tenant with nothing to run, by default: all with a figure but quickjs-emscripten, and secure-exec within the spread | By default a process of its own for each tenant, as above. What an isolate of V8 takes next to an instance of QuickJS is not taken apart |
| Memory of the whole service | by default `vm`, and isolated-vm in the service by a few MiB. Before the programs: `vm`, isolated-vm in the service, Deno and `worker_threads`, by default also quickjs-emscripten. Pages of program files: all but secure-exec, GraalVM and Deno | isotape's worker is a program of its own next to Node, with a V8 of its own, and the first one is there from the start |
| How much the process grew with a program that fills memory, 128 MiB allowed | `ArrayBuffer`s of 100 bytes: quickjs-wasi, isolated-vm, `run`, secure-exec and Deno. One object with new keys: quickjs-wasi, isolated-vm, Deno, whose process for that one program ended over it, and secure-exec and `worker_threads`, whose process for all tenants did. A `Map`: quickjs-wasi, and secure-exec and by default `worker_threads`, whose processes ended over it. JSON: quickjs-wasi, `run` and Deno. Objects, and the large function: quickjs-wasi. `ArrayBuffer`s of 1 MiB and shared ones, by default: quickjs-wasi and isolated-vm. An array longer than V8 can make: the three with QuickJS | For an object with many keys V8 needs the old table and a larger one at once ([#61](https://github.com/rifty-labs/isotape/issues/61)). Why others with V8 grew less there is not taken apart, nor are the other lines |
| Host calls, one after another | GraalVM, quickjs-emscripten, quickjs-wasi and `vm`. isolated-vm in the service was ahead of `shared-process` in all 6 starts, though the ranges overlap | Each call and each answer crosses to another process. In the service's process it crosses to another thread at most. With the calls all together only `vm` is faster, but there isotape has its isolate made earlier: see below the table |
| Bytes as input | quickjs-emscripten and `vm` | The service copies [large bytes](../../docs/api.md#large-bytes) into a file in memory, and the worker copies them from there to the program. These two run in the service's process, so nothing has to cross. With 32 MiB isotape's default took 16 to 21 ms in five starts and 66 in one; why is not known |
| A program that computes | `vm`. isolated-vm was ahead in 4 or 5 of 6 starts, in a Node of its own only with a new text, which is within the spread | Not taken apart |
| The small program before another tenant's endless loops start, the time 99 of 100 stay within | quickjs-emscripten. GraalVM and isolated-vm were ahead in 5 or 6 of 6 starts, though most of the ranges overlap | Not taken apart. While the loops run isotape is the least disturbed |
| Event loop at work, by default and with `shared-process` | isolated-vm in a Node of its own, but for host calls and bytes as input; with the small environment, and by default with the program that computes, the ranges overlap. Host calls one after another: quickjs-emscripten and `vm`, and within the spread quickjs-wasi and `worker_threads`. 32 MiB of input: quickjs-emscripten and `vm` | isotape's client writes and reads the messages of its own protocol in JavaScript, and takes what comes back for hostile. The harness's bridge to the second Node uses Node's channel and trusts it |
| The same, by default only | New tenants: `worker_threads`, and right after another one, with the small program, also quickjs-wasi and `vm`. Many tenants: quickjs-emscripten and `vm` | New tenants, and 100 tenants in turn: the service takes over the pipes of each new process. With 64, where every tenant has its process already, not taken apart |
| Longest stop of the event loop, by default and with `shared-process` | 32 MiB of input: `vm` and quickjs-emscripten. The small program of one tenant: `vm` and quickjs-emscripten, though the range of the second overlaps with that of isotape's default. Host calls all together: `vm`. Many tenants, and the large environment 100 ms after the program before: isolated-vm in a Node of its own. Ready bytes: `vm` and isolated-vm in a Node of its own | Not taken apart |
| The same, by default only | New tenants right after another one: isolated-vm in a Node of its own; with the small program also isolated-vm in the service, quickjs-wasi, `worker_threads` and `vm` | Not taken apart |

**In every line with one program after another, a part of isotape's time is work done earlier**, host calls, bytes and
the program that computes included: in the pause after each program it makes the isolate for the next one. For a new
tenant it does so only with `shared-process`; by default it keeps a process ready. `run` and secure-exec keep processes
or threads ready, too. The others make all of theirs while the clock runs. That can be all of isotape's lead in the
short lines, also where it takes half or a quarter of another's time: in [an earlier
hint](https://github.com/rifty-labs/isotape/pull/228), without Node around it, an isolate made ahead saved about 1.4 ms
of a small program. How much it is here was not measured. A service without pauses has less of it; the lines with many
tenants at once show one.

### Older hints

25 December 2026, commit 73a85e5c: [what each costs](results/20261225T231101Z-linux-x64-73a85e5-cost.md) and
[what each protects from](results/20261225T203646Z-linux-x64-73a85e5-protection.md). They have no large environment, no
ready bytes and no new texts, three programs that fill memory instead of twelve, and "cannot" where a candidate stores no
state. All bytes of an input were the same then, and now they are mixed: GraalVM gets them as text, so its lines with
bytes do not compare with the newest ones. And the harness kept what isolated-vm, quickjs-wasi, `vm` and GraalVM had
compiled from the first run of a text on, now from the second.

[24 December 2026, commit 7f06d2d](results/20261224T062432Z-linux-x64-7f06d2d.md), with bare V8, isotape, isolated-vm
and quickjs-wasi alone. **They were taken too early**, and stay only as a record. Every time and rate in them was taken
after only 2 to 220 programs. The harness did not look whether the engines had come to their usual speed by then; now
every service runs for seconds first. With the small program of one tenant quickjs-wasi had not: V8 goes on for a few
seconds to make QuickJS's WebAssembly faster. And the harness made a call for each part of a program's input, where one
is enough now. So quickjs-wasi looks slower there than it is, in favour of isotape and isolated-vm. What the early start
does to the other lines is not known. In them neither isotape nor bare V8 had an isolate ready, and both compiled the
program for every run. What hostile programs did stands there as one run each, with less time for those that fill memory
than they have now. One object with new keys could then end isotape's process, and with `shared-process` the neighbour's
program with it. In the newest result the neighbour finished in all five runs. That is no promise: [the
documentation](../../docs/api.md#programs-that-do-not-stop) says when a process is still given up.

## Run it

```sh
node bench/compare/compare.ts
```

It needs

- linux-x64 as new as Debian 12 or Ubuntu 24.04: glibc 2.34, libstdc++ 6.0.30, `setpriv` and `prlimit` of util-linux,
  and, for `run`, `/usr/bin/bwrap` 0.8.0 or newer (bubblewrap), which must be allowed to make user and network
  namespaces. Ubuntu 24.04 forbids that; `.github/workflows/compare.yml` has the setting that allows it
- Node 24 from 24.14.1 on, or 25.8.2 or newer, [rustup](https://rustup.rs), a C compiler, Python 3 or curl,
  no `config.toml` for cargo but the one of this repository
- two processors or more. With one, secure-exec lets one call of a program be on its way at a time (see "100 host calls"),
  the harness's waiting program has it, and the hostile programs next to it come to no end
- 12 GB of free memory, a network the first time, and a commit without local changes
- **5 GB of disk.** The first start downloads a Node, a JDK, GraalVM's libraries, about 400 npm packages, and for
  isotape its crates and a prebuilt V8. Unpacked, `.cache/` has 1.5 GB, `node_modules/` 1.4 GB, more than half
  of it secure-exec, and `target/` 1 GB. Delete the three to get rid of that. What Cargo downloads and the Rust that rustup
  installs are where they are for every build. `check` with one name downloads all of it, too

It takes hours, most of them pauses, and writes `results/<time>-<platform>-<commit>.json` and, made from it, the tables
as `.md`. **It runs hostile programs, some of them without any protection.** They only do what `work.ts` says, but do not
run it on a machine that must not stop.

```sh
node bench/compare/compare.ts cost         # only what each costs: the first part of a result, in a file with -cost
node bench/compare/compare.ts large        # only what a large environment and large bytes cost: the second part, with -large
node bench/compare/compare.ts protection   # only what each protects from: the third part, in one with -protection
node bench/compare/compare.ts check        # everything once, right results or an error, no figures
node bench/compare/compare.ts check deno   # the same for candidates/deno.ts alone
node bench/compare/compare.ts own          # only isotape and bare V8, no hostile programs; in the CI of every PR
node bench/compare/compare.ts show FILE    # print a result again, without notes added later
```

## Who takes part

| Column | Version | How it is used, and where its documentation says so | Licence |
|---|---|---|---|
| bare V8 | the `v8` crate of this repository | The baseline of [`bench/`](../README.md): the least code around V8, without a service, a time limit or a second thread. A floor for what runs on V8, not a choice; and a floor only where its isolate is ready if isotape's is, see "time" under [What is measured](#what-is-measured). The input is part of the program's text | |
| isotape | this commit | `new Isotape()`, [README](../../README.md) | MIT |
| isotape, `shared-process` | this commit | the same with `placement: 'shared-process'` | MIT |
| isolated-vm, in the service | 7.0.3 | As in the example of [its README](https://github.com/laverdet/isolated-vm#examples): isolate, context and script made at once, the program run asynchronously; `timeout`, `memoryLimit`, cached data for a text seen before, `--no-node-snapshot`, `process.abort()` in `onCatastrophicError`. A prepared environment is code that runs for each program, with cached data too, and in a thread of its own (`compileScript`, `run`), so that it does not stop the event loop. Ready bytes are an `ExternalCopy` of a `SharedArrayBuffer`, because the README says "`SharedArrayBuffer`s will simply copy a reference to the existing memory": nothing is copied, and programs see what others write there | ISC |
| isolated-vm, in a Node of its own | 7.0.3 | The same in a second Node process for all tenants, because the README says "It's a good idea to keep instances of `isolated-vm` in a different nodejs process". The harness brings the messages between the two, says when the second one has ended, and starts another (`apart.ts`) | ISC |
| quickjs-wasi | 3.10.0, not the latest | As in [its README](https://github.com/vercel-labs/quickjs-wasi#readme): the module compiled once, a new instance for each program, `memoryLimit`, `interruptHandler`, `snapshot` and `restore`; and from its types, `compile` and `evalBytecode` for a text seen before. Objects go in as JSON, all else as such. It runs in the service's own thread. 3.11.0 came out on 25 December 2026, three days before the newest hints were taken. It has a new, experimental way to store a prepared state without a copy of the whole memory (`experimental_prepareCheckpoint`), which is not tried here and could change the line with a prepared environment | MIT |
| quickjs-emscripten | 0.32.0 | [Its README](https://github.com/justjake/quickjs-emscripten#readme): a new runtime for each program, `setMemoryLimit`, `setMaxStackSize`, `setInterruptHandler`. The limit of the stack is 160 KiB: with the 320 of the README's example, endless recursion sometimes filled V8's own stack first, and its author advises to [set it so that this does not happen](https://github.com/justjake/quickjs-emscripten/issues/60). A WebAssembly module for each tenant, because `getQuickJS` says "If you need strictest possible isolation guarantees, you may create a separate QuickJSWASMModule"; all are made from an engine compiled once (`wasmModule` of its types). It runs in the service's own thread. Numbers and `null` cross as such, bytes with `newArrayBuffer`, all else as JSON. The code of a prepared environment is compiled and runs for each program: `evalCode` can only compile, too, but the package has no call that runs what that gives | MIT |
| `run` | 3.0.0 | [Its README](https://github.com/vercel-labs/run#readme): `createRunner`, `limits`, `hostFunctions`. Each program is a QuickJS in a process of its own, inside `bwrap`. It has no input: JSON goes into the source, bytes come from a host function, in parts of 2 MiB, because one answer may have 4 MiB as text by default, and 16 parts at a time, because no more than 64 MiB of text may wait for its process. The code of a prepared environment is a module that each program imports (`moduleLoader`). Three of its limits are raised where that code or the bytes would not fit otherwise: `maxSourceBytes`, `maxHostFunctionOutputBytes` and `maxContinuationBytes`. Since 3.0.0 not Node runs its QuickJS, which is WebAssembly, but [a program of its own](https://github.com/vercel-labs/run/pull/110), so this version computes more slowly than 2.x. And a program starts faster with its default of 64 MiB than with the 128 that all get here | Apache-2.0 |
| secure-exec | 0.2.21, not the latest | [Its documentation](https://rivet.dev/secure-exec/docs): `init()` at the start, a new VM for each program as its `evaluate` makes one, `timeoutMs`, `v8HeapLimitMb`. All VMs run in one process next to the service, its default (see its `sidecar` option below). Bytes go in as files. The code of a prepared environment and ready bytes are files of the service that each VM sees (`hostDirMount`). It has snapshots of V8 with code in them, but its documentation offers them for the packages of its agents only, so they are not used. `defaultSoftware: false`, because no program here uses the shell tools it brings otherwise. A VM kept for a tenant would be faster, by [its own benchmark](https://github.com/rivet-dev/agentos/blob/v0.2.21/secure-exec/docs/content/docs/benchmarks.mdx) of 0.2.20, but the files of one program would be there for the next, and its [security model](https://github.com/rivet-dev/agentos/blob/v0.2.21/docs/content/docs/security-model.mdx) says "prefer a fresh VM per untrusted or high-risk task". Not 0.2.22, which npm installs by default (of 0.5.0 there are only release candidates so far): its source differs [only in scripts for building and publishing](https://github.com/rivet-dev/agentos/compare/v0.2.21...v0.2.22), and the shell tools are packed anew. But the program in its package for linux-x64 is four times as large, with information for a debugger and checks of its arithmetic, and in secure-exec's own benchmark a fresh VM takes several times as long with it | Apache-2.0 |
| GraalVM, community build | 25.6.5.1 | [Its guide to sandboxing](https://github.com/oracle/graal/blob/vm-25.6.5.1/docs/security/polyglot-sandbox.md): `SandboxPolicy.UNTRUSTED` with `js-isolate-community`, an engine for each tenant ("Guest code of different trust domains has to be separated at the Polyglot engine level"), a new context for each program, the `Source` of each program kept, so that its compiled code is kept, too ([guide to embedding](https://github.com/oracle/graal/blob/vm-25.6.5.1/docs/reference-manual/embedding/embed-languages.md)), `MaxCPUTime`, `MaxHeapMemory`; and 1024 MB `MaxIsolateMemory` for a tenant, as in the guide's example. Its engine can also run in a process apart (`engine.IsolateMode=external`), which the guide calls experimental, so it is not used. The service is written in Java (`graalvm/Service.java`) and runs on Temurin 25.0.5.1. Numbers of host calls cross as such, all else as JSON, because this policy lets no lists, maps or buffers of the host through, and bytes as texts of 4 MiB with a character for every two, which a loop in the guest puts into an array. The code of a prepared environment is a `Source` as well, which runs in each context. GraalVM can also store an engine with its compiled code ([auxiliary engine caching](https://github.com/oracle/graal/blob/vm-25.6.5.1/truffle/docs/AuxiliaryEngineCaching.md)), but not with this policy: "can only be used up to the TRUSTED sandbox policy" is its error | MIT, UPL |
| Deno | 2.9.10 | A process for each program, without permissions, with `--v8-flags=--max-old-space-size`. Where the service has bytes ready, a program may read the one file with them (`--allow-read=FILE`), and nothing else. The code of a prepared environment is a file for `--preload`, of which Deno keeps what V8 has compiled. [Its documentation](https://docs.deno.com/runtime/fundamentals/security/) recommends for untrusted code, all together, a web worker with fewer permissions, the system's own sandboxing and a virtual machine. Here is only Deno. It has no limit of time, so a timer of the harness ends it (and `setpriv`, if the service ends first), and no way to call the service, so the harness brings calls and values over the pipes (`inside/deno.js`) | MIT |
| `worker_threads` | Node 26.15.1 | [Node's documentation](https://nodejs.org/api/worker_threads.html): a new worker for each program, `resourceLimits`; a timer calls `terminate()`. The page advises a pool of workers; here is none, because every program gets a fresh one. The code of a prepared environment runs in each worker, with cached data of `vm.Script`; ready bytes are a `SharedArrayBuffer`, and programs see what others write there. **No security boundary.** Node's SECURITY.md: "Node.js trusts the code it is asked to run" | MIT |
| `vm` | Node 26.15.1 | [Node's documentation](https://nodejs.org/api/vm.html): a script compiled once, a new context for each program, with an ordinary global object (`vm.constants.DONT_CONTEXTIFY`), `timeout`. The code of a prepared environment is such a script, too, and ready bytes are the service's own array, so programs see what others write there. **No security boundary.** The same page: "The `node:vm` module is not a security mechanism. Do not use it to run untrusted code." | MIT |

Each file in `candidates/` is one of them, and all there is between it and the harness. GraalVM's is
`graalvm/Service.java`. We wrote them, not the authors of the products, and some work of our own may still be in the
times of a candidate. If you see some, or a better way to use a product, please open an issue or a pull request.

- Every service but GraalVM's, and isolated-vm's second process, is the same Node 26.15.1. isolated-vm's README names
  Node 26 for version 7.
- Not every V8 is the same one. isotape and bare V8 have that of the `v8` crate, with flags of their own and with
  compressed pointers: a reference in the heap takes 4 bytes. isolated-vm, `worker_threads` and `vm` have that of their
  Node, where it takes 8. So the same objects need less memory with isotape, and more of them fit into 128 MiB. Deno and
  secure-exec bring their own. The result names the first two versions. In the line of the program that computes, that
  can be a part of the difference.
- isolated-vm makes an isolate, a context and a script synchronously, as its example does. It has asynchronous ways,
  too, which leave the event loop more time. Here only the code of a prepared environment goes that way.
- Most sides start a text seen before from what was compiled earlier; `run`, quickjs-emscripten, secure-exec, Deno and
  `worker_threads` compile it again. isotape keeps that when a tenant's second run of the text in one process has ended,
  and only for this tenant. A process that has ended has taken it along, and none is made while more than half of the
  process's heap is taken: with many tenants isotape compiles more often. With isolated-vm, quickjs-wasi and `vm` the
  harness hands in what was compiled when a text came for the second time, to all tenants, so the first program of a new
  tenant has it, too, if other tenants have run the text. GraalVM keeps it for each tenant, also from the second time on.
  From the second and not from the first, because making it takes time, and a text that never comes again has nothing of
  it.
- Every program gets a fresh isolate, or the candidate's equal of one. Nothing of an earlier run is there, but
  for ready bytes with isolated-vm, `worker_threads` and `vm`: there a program sees what earlier ones have written.
- Limits: 128 MiB for objects and 128 MiB for `ArrayBuffer`s. The others have one number for both, or for objects alone;
  they get 128 MiB, and the harness adds nothing where a limit is missing. isotape has a third limit that cannot be set:
  256 MiB for what V8 needs [outside its heap](../../docs/api.md#memory-of-a-program): for `Intl`, WebAssembly,
  `JSON.parse`, to compile, and for what each of many small `ArrayBuffer`s takes besides its bytes. So on the lines with
  those its process may grow by more than the two numbers, and most with the small buffers.

### What they say of their limits, and what was seen

Here is what the documentation says of each limit, next to what this harness saw: the words a program ended with, and by
how much a process grew. It does not look into the engines. The calls are those of the table in the result.

| Candidate and call | Its documentation | Seen here |
|---|---|---|
| quickjs-emscripten 0.32.0, `runtime.setMemoryLimit(134217728)` | [Source](https://github.com/justjake/quickjs-emscripten/blob/df4efb9ef2cb25c417ecb57986da462d11b244ed/packages/quickjs-emscripten-core/src/runtime.ts#L281-L284): "Set the max memory this runtime can allocate." | Every program that fills memory and could run ended with "out of memory", or with `null` instead of an error (the `Map` and the JSON text). The process had grown by about 430 MiB with the one object with new keys, by 680 to 840 with objects, `ArrayBuffer`s of 100 bytes, the `Map` and the JSON text, and by about 1670 with the large function. With `ArrayBuffer`s of 1 MiB, shared ones too, the program went on past 128 MiB until the memory of the whole module was full, at about 2 GiB. The package builds that memory with a maximum of 2 GiB. It also takes one from outside (`wasmMemory`), which can have a lower one. That is not used here: the package does not call it a limit, and it would be one for all programs of a tenant |
| `run` 3.0.0, `limits.memoryLimitBytes: 134217728` | [README](https://github.com/vercel-labs/run/blob/run%403.0.0/packages/run/README.md), "Errors and retries": "Guest memory limits do not cap total process memory." | Every program that fills memory and could run ended with "out of memory". The process had grown by about 510 MiB with objects, the one object with new keys, `ArrayBuffer`s of 100 bytes and the `Map`, by about 620 with those of 1 MiB, and by about 100 with the JSON text |
| secure-exec 0.2.21, `createVm({ limits: { jsRuntime: { v8HeapLimitMb: 128, cpuTimeLimitMs } } })` | [Limits](https://github.com/rivet-dev/agentos/blob/v0.2.21/docs/content/docs/resource-limits.mdx): "Guest JavaScript V8 heap, in MiB". It names none for `ArrayBuffer`s. For memories of WebAssembly it has `resources.maxWasmMemoryBytes`, "WASM linear memory, in bytes", which is 128 MiB by default and stays so here | Four programs ended with "execution exited with code 1", and `onLimitWarning` named `v8_heap_bytes`. The process had grown by about 170 MiB with objects, 430 with the JSON text, 480 with `ArrayBuffer`s of 100 bytes and 910 with the large function. With `ArrayBuffer`s of 1 MiB, shared ones, and WebAssembly's memories (1 MiB each) and modules it grew by more than 3 GiB, and the harness ended it. The two with formats could not run. For the one object with new keys and the `Map` see the next row |
| The same, one tenant's program and the others | [Security model](https://github.com/rivet-dev/agentos/blob/v0.2.21/docs/content/docs/security-model.mdx): "A crash, resource exhaustion, or escape attempt is contained to a single VM; other VMs keep running, even when they share a sidecar process." The page begins with: "agentOS is in beta and still undergoing security review." | Three of the programs ended the process that all VMs share: the one object with new keys, the `Map`, and the array longer than V8 can make. The neighbour's call never came back then, and the next call failed. That is the default. "Advanced: the embedded API exposes explicit sidecar handles to isolate a group of VMs in their own process" ([Embedded](https://github.com/rivet-dev/agentos/blob/v0.2.21/docs/content/docs/embedded.mdx)). This harness has no line with that |
| GraalVM 25.6.5.1, `sandbox.MaxHeapMemory=128MB`, `engine.MaxIsolateMemory=1024MB` | [Guide to sandboxing](https://github.com/oracle/graal/blob/vm-25.6.5.1/docs/security/polyglot-sandbox.md): "This is not a hard limit as the efficacy of this option (also) depends on the garbage collector used." | Objects without end and the large function ended with "Garbage-collected heap size exceeded". That does not name a limit; we take it for the second, which is that of the tenant. `SharedArrayBuffer`s ended with "Cannot reserve 1048576 bytes of direct buffer memory", at 1024 MiB, which is the tenant's, too. With these three the process had grown by 1110 to 1150 MiB. The others that could run ended with "Maximum heap memory limit of 134217728 bytes exceeded", the first: at about 200 MiB with `ArrayBuffer`s of 1 MiB, 600 with formats for dates, 690 with the one object with new keys, and 830 to 950 with formats for numbers, `ArrayBuffer`s of 100 bytes, the JSON text and the `Map` |
| Deno 2.9.10, `--v8-flags=--max-old-space-size=128` | [Security](https://docs.deno.com/runtime/fundamentals/security/) names no limit of memory, and advises the system's own means for untrusted code | Seven programs ended Deno's process with "out of memory", and only that process. It had grown by 180 to 220 MiB with objects, the one object with new keys and the JSON text, by about 370 with the `Map`, 520 with `ArrayBuffer`s of 100 bytes, and 870 to 940 with formats for numbers and the large function. With `ArrayBuffer`s of 1 MiB, shared ones, WebAssembly's memories and modules, and formats for dates it grew by more than 3 GiB, and the harness ended it |
| `worker_threads` of Node 26.15.1, `resourceLimits: { maxOldGenerationSizeMb: 128 }` | [Node](https://nodejs.org/download/release/v26.15.1/docs/api/worker_threads.html): "These limits only affect the JS engine, and no external data, including no ArrayBuffers. Even if these limits are set, the process may still abort if it encounters a global out-of-memory situation." | Five programs ended with "reaching memory limit". The process had grown by about 180 MiB with objects, 380 with the JSON text, 560 with `ArrayBuffer`s of 100 bytes, and 810 to 890 with formats for numbers and the large function. With `ArrayBuffer`s of 1 MiB, shared ones, WebAssembly's memories and modules, and formats for dates the service's process grew by more than 3 GiB, and the harness ended it. Three programs ended that process themselves: the one object with new keys, the `Map`, and the array longer than V8 can make |
| `vm` of Node 26.15.1, `timeout` | [Node](https://nodejs.org/download/release/v26.15.1/docs/api/vm.html) names no limit of memory | With ten of the twelve programs that fill memory the service's process grew by more than 3 GiB, and the harness ended it. The one object with new keys and the `Map` ended with an error of V8, which can make no larger table, and the process had grown by about 1060 and 870 MiB |

quickjs-wasi 3.10.0, with `memoryLimit`, ended every program that fills memory and could run with "out of memory", and the
process had grown by 90 to 145 MiB.

isolated-vm 7.0.3, with `memoryLimit`, ended nine of the twelve with an error that names memory or the allocation of an
`ArrayBuffer`. The process had grown by about 130 MiB with `ArrayBuffer`s of 1 MiB, shared ones too, by 180 to 250 with
objects, the one object with new keys and `ArrayBuffer`s of 100 bytes, by 630 to 680 with the JSON text and the `Map`, by
up to 930 with formats for numbers, and by about 1690 with the large function. With WebAssembly's memories and modules and
with formats for dates it grew by more than 3 GiB, and the harness ended it.
[isolated-vm's README](https://github.com/laverdet/isolated-vm/blob/v7.0.3/README.md) calls that limit "more of a
guideline instead of a strict limit", and goes on: "A determined attacker could use 2-3 times this limit before their
script is terminated." The array longer than V8 can make ended the process that all its tenants share: the service, or the
second Node.

isotape, with `heapMiB: 128` and `buffersMiB: 128`, ended each of the twelve with its limit `'memory'` or with an error
that names what could not be had. The process had grown by 130 to 150 MiB with `ArrayBuffer`s of 1 MiB, shared ones, and
WebAssembly's memories, by 140 to 280 with objects, the JSON text, the one object with new keys and WebAssembly's modules,
by 290 to 370 with formats and the `Map`, by about 460 with the large function, and by 560 to 580 with `ArrayBuffer`s of 100
bytes. [Its documentation](../../docs/api.md#memory-of-a-program) gives no fixed figure for how far one program can pass
its own limit, only a bound for the whole process. With `shared-process` two programs ended the process that all tenants
share, the JSON text and the array longer than V8 can make, and the neighbour's program was lost with it, in each of the
five runs. By default each tenant has a process of its own, and the neighbour finished; but
[other programs of the same tenant can be lost](../../docs/api.md#programs-that-do-not-stop).

### Left out

| | Why |
|---|---|
| vm2 | Its README: for "completely untrusted sources […] we strongly recommend using a solution with stronger isolation guarantees" |
| workerd | Its README: "`workerd` is not a hardened sandbox" |
| secure-eval-worker | Its README calls what it is built on "not a complete security boundary against malicious code" |
| SES | No limit on memory or time: its README names "availability and memory-exhaustion threats a `Compartment` cannot mitigate" |
| Javy | Compiles a program to WebAssembly. What runs it is up to you |
| hyperlight-js, microsandbox, Firecracker | Virtual machines: they need access to the processor's virtualization, which many servers do not have |
| gVisor, containers | They isolate a system with a Node in it, not a program |
| LLRT | Its README: "an experimental package […] intended only for evaluation purposes" |
| Services in a cloud | They need an account |

### Licences and published results

Read on 2026-12-24. This is a reading, not legal advice.

- **GraalVM.** The community build, which takes part, is under MIT and UPL. Oracle's own build (`js-isolate`) is under the
  [GraalVM Free Terms and Conditions](https://www.oracle.com/downloads/licenses/graal-free-license.html), last updated
  12 June 2023; that text has no clause about benchmarks or about making results known either. Oracle's build does not
  take part, and it may be faster.
- All others are under open licences without such a clause.

## What is measured

All times are taken in the service, from handing over the program to holding its result; those of bare V8, which has no
service, in its own process, and for a new tenant from the start of that process. What a candidate puts away after that
is not in the time, but it is in the event loop's work. So is the little that the harness does there, the same for all.
Every result is compared with the expected one after the clock has stopped. "programs a second" is another matter: it is
of the whole round, with the comparing and the putting away. `work.ts` has the programs.

| Line | What it is |
|---|---|
| time | One program after another, and the middle one of a series. The small program: 20 that do not count and 30 that do; for new tenants 5 and 15, or 1 and 3 where they are 3 seconds apart. Fewer where a program is long: `work.ts` has the numbers. An engine and a service get faster while they run, long after 20 programs. So in every new service one tenant's programs first run for 5 seconds, before new and many tenants and the endless loops, too; for 20 with GraalVM, which compiles a program again and again for more speed. Bare V8 has no service, and only the programs that do not count. After each program there is a pause, of 1 ms where nothing else is said. In it isotape makes the isolate for the next program, so that program mostly finds it ready, with what isotape itself adds to it, or with the prepared environment loaded; for a new tenant only with `shared-process`. So in the lines that say so bare V8 makes its isolate in the pause, too. No program runs faster by that: a part of the work is done earlier |
| event loop at work, for each program | Time in which the service could do nothing else. For a candidate that runs programs in the service's thread, that is all of it. It is taken by the clock, so where processors are few, waiting for one can be in it. "–": GraalVM's service is written in Java and has no event loop; each caller is a thread |
| longest stop of the event loop | How much later than due a timer of 1 ms came, at worst, in 10 programs of a series of their own, one right after another, each in an event of its own; or in 2 where the pause is longer than 1 ms, with that pause; or in two for each tenant where there are many. There, programs that run in the service's thread one right after another can count as one stop |
| first one of a new tenant | The service has run programs before, this tenant has not. For bare V8 it is a new process. With isotape's default every tenant has a process; one stands ready for the next new tenant, and isotape starts another one when the first runs of all tenants have ended, or after one to two seconds. So there are two lines: new tenants one right after another, where nearly each waits for a start, and 3 seconds apart. `run` and secure-exec keep up to four processes or threads ready as well. The pause is the same for all, and what the service does for the start of the next process counts as work of the event loop |
| a text that is new each time | The program that computes, with a number in its text that no run has had, as when an agent writes a new program for each step. Nothing that was compiled earlier fits it. The service is as warm as on the other lines: for the same seconds before, one tenant's programs ran, each with a new text. Bare V8 has the same text each time and compiles it anew |
| from the start of the service's process | The clock starts before the process does, and stops when the harness has the result of the small program. The process is Node with the harness's service (`service.ts` and `work.ts`), and with GraalVM a JVM with the harness's `Service.java`, compiled earlier, without flags for a quicker start. `prlimit` and `setpriv`, which start each service, are in the time, and so is what a candidate puts away after the program, as far as it does that before the answer is there: isotape, Deno, `worker_threads`, secure-exec and isolated-vm's second Node can go on with it afterwards. isolated-vm's Node starts with `--no-node-snapshot`, as its README demands, and takes longer for that. The second figure is the part of it up to where the service has its own code and begins to load the candidate. The rest is loading the candidate, its first program, and the way of the question and the answer between harness and service. Each figure is a middle one of its own, so the difference of the two is only about that rest. The middle of 5 starts, after one that does not count, because it may have to read the files from the disk. For bare V8 it is its process alone, up to the result inside it |
| with a prepared environment | Trusted code has run in the global scope before the program. isotape and quickjs-wasi store the state that the code left, and each program starts from that. The others have no such way that their documentation advises (isolated-vm has a function for it, of which its README says "You should not use this feature"), so with them the code runs again before each program, compiled earlier where the candidate can keep that. The first table of a result says how each does it. In results from before that, the others stand with "cannot" |
| 9 MB of code in the environment | The same with a real library: `typescript.js` of TypeScript 6.0.3, one file of 9 MB, and after it one line that makes it a global variable. One program only asks for its version, the other has it translate 47 lines of TypeScript. Both come 1 ms and 100 ms after the program before: what a candidate does ahead of the next program may not be done after 1 ms. In the lines with 1 ms bare V8 loads its stored environment while the clock runs, in the others it does so between two programs, off the clock. On the lines of this part up to 50 programs count, at least 7, and no more after 5 seconds; the table says how many there were. In each start the harness takes the average and that number, and the table has the middle one of each. Two figures say how long they took. The middle one is what most lines here have; the average stands beside it because with a pause of 1 ms isotape's next isolate is ready for only about every second program, so its times are of two kinds, and the middle one can be of either |
| the function called once before the environment was put away | V8 mostly compiles a function only when it is called for the first time. So the code of the environment ends with one call of the function that the program will use, with another, short text. That takes part of the work out of the programs only where a candidate puts away what was called: isotape, quickjs-wasi and bare V8 store the state after it, and `worker_threads` makes its cached data after it, as the example in [Node's documentation](https://nodejs.org/download/release/v26.15.1/docs/api/vm.html#scriptcreatecacheddata) does. [isotape's documentation](../../docs/api.md#call-once-what-programs-will-use) advises it, too. The others run the code for each program, so the call would only be one more thing to run, and they have no figure here: the line above is theirs |
| 64 MiB of bytes that the service has ready | The service has one array before any program comes, and each program reads 16 bytes of it. A candidate may keep the array once for all programs. Where that is memory that programs share, the first table says whether a program sees what another has written there: with isotape it does not |
| made once, before all programs | What the service waits for one time: the environment stored or compiled, or the ready bytes kept. It is not in the times of the programs. "–": nothing is made ahead for this candidate. Bare V8 does store its environment, but the harness measures neither of the two times for it. Beside it stands the first program after that, in a service that has run none, because much of the work can come only there. isotape starts the tenant's process and gives it the state or the bytes only with the first program that needs them, and by default each tenant's process gets them anew. GraalVM compiles the environment with the first program of each tenant, and Deno keeps what V8 compiled only once a program has run. isolated-vm's second Node starts in "made once". `run`, quickjs-emscripten and secure-exec compile the environment for every program. So look at the two figures together |
| 100 host calls | Each adds one to a number. isotape lets 64 calls of a program be on their way at once by default; of 100 together, 36 wait in the isolate. `run` lets 32 by default (`maxInFlightBridgeRequests`). secure-exec lets as many of its whole process as there are processors for it, at most 4 ([source](https://github.com/rivet-dev/agentos/blob/v0.2.21/crates/runtime/src/lib.rs), `blocking_worker_threads`), and its types have no option for it. For the others this harness found no such limit. isolated-vm (`applySyncPromise`) and `run` (`syncHostFunctions`) also have calls that stop the program until the answer is there. With those no two can be on their way at once, so both lines use the ordinary ones |
| 64 and 100 tenants, 16 small programs at once | 16 callers, each starting the next program when it has a result, the tenants in turn. isotape keeps a process for each tenant, by default at most 64 on a machine with up to 16 GiB of memory, and more on a larger one, up to 256 (`maxProcesses`). With 64, 64 tenants all have theirs, and of 100 nearly every one has lost it when its turn comes. From 25 GiB on all 100 have theirs, so this line then shows something else. Every tenant has run before. The time counts from when a caller wants the program, so waiting for the event loop is in it |
| while another starts 32 endless loops | One tenant starts 32 programs that only the time limit ends, each in an event of its own. Another runs the small program again and again meanwhile. The time counts as in the line above. isotape lets one tenant run 8 at once and keeps the others waiting. `run` takes at most 32 at once in the whole service by default, fewer if memory is short (`setMaxWorkers` changes it), and refuses more: the other tenant's are then gone, and "endless loops refused" counts them; the neighbour's are started again after 10 ms, and "not taken at first" counts how often that was so. secure-exec fails a program that has waited 31 seconds for something inside (`ERR_AGENTOS_BRIDGE_CALL_TIMEOUT`), and its types have no option for it; that counts in the same way. The time limit of a loop counts from when the program starts with Deno and `worker_threads`, where a timer of the harness is the limit; the other candidates count as they do. The others have no such limit, and the harness adds none. A loop that ends in another way than by its time limit stops the harness with an error. "p99" is the time 99 of 100 stay within; with fewer than 100 programs it is the slowest one |
| memory of the whole service | Not a difference but all that the service's processes have for themselves, counted as in the next row, while a program of each of 16 tenants waits and holds 100,000 small objects. "the same before these programs": the service has run three small programs of one tenant. Node or the JVM and the harness are in both. The pages of program files are apart, and each page counts about once: Linux divides it among all processes that have it (`Pss_File`), so a part of a system library belongs to programs outside the service. isotape's worker does not let Linux tell that of it, so of all its workers the one with the most such pages counts, with all of them (`RssFile`). Memory that several processes of a service share is counted in each of them. The harness asks Node and Java to collect their garbage first. It has no way to ask the engines, and how much a JVM gives back to the system then is up to it: the range over the starts shows how far that goes. With secure-exec not all 16 calls have come to the service at the time, see the last column and "100 host calls"; how many of the programs hold their objects by then is not known |
| memory | Of all processes of the service together, without the pages of program files, which processes of one program share (`RssAnon` and `RssShmem` of Linux). isotape's worker is a program of its own next to Node, so its file pages come on top, once. What a candidate has only once stands in every reading and so in no difference: isolated-vm's second Node, and of isotape its first worker, the small process that starts the workers, and the worker kept ready for the next tenant. Every Node process collects its garbage before a reading, and so does GraalVM's Java, but not the engines in it: they have no call for that. A service that does not do that has more, above all with a candidate in its own process. Compressed pointers (see above) make isotape's figures smaller. Each figure is the difference of two readings, divided by 16; one near 0 can come out below it. "a program that waits": 16 tenants, each with a program that waits for the service, against none. "a tenant with nothing to run": after those have ended, 16 new tenants do the same, and it is what the service has more when they have ended, too. What a service keeps from the first 16 programs at the same time (threads, memory it does not give back) is in the first figure and not in the second. So the first says what 16 waiting programs take of a service that had none, and not what one more adds to a busy one: that can be less, above all for isolated-vm, which keeps much of it. The last column says how many of the 16 calls had come to the service when the memory was read. The harness waits until all have come, or until none has come for 10 seconds, and for the first one up to 2 minutes; GraalVM's service waits for all 16. Then it waits 3 seconds more and reads. Below 16, the other programs still wait to make that call: with secure-exec only some calls are on their way at once (see "100 host calls"). If the processes of the service together take more than 8 GiB at any time, the harness ends it, and the table says so. That is 512 MiB for each of 16 tenants, and less than the 1 GiB that GraalVM may take for each here, as in its guide's example. Not 32, because fewer than 32 programs with 128 MiB fit into one process of isotape's `shared-process`, and for the others it starts a second one |

**In turns.** Each of 6 starts takes every line once, and for each line every side once, each in a service of its own.
The first one is another candidate in each start, a sixth of them further on, and every second start goes through them
backwards. One that has no figure on a line is passed over. Only one is at work at a time. The table gives the middle of
the starts, and in brackets the least and the most; of an even number, the middle is the lower one of the two.

## What the hostile programs do

Twelve of them fill memory. They were chosen by the kinds of memory a program can take, not by who does well: objects;
tables, as one object with many keys and as a `Map`; buffers, large, small and shared; memories and modules of
WebAssembly; the formats of `Intl`, which are for the most part memory outside V8's heap; what V8's compiler takes for
a large function; and what `JSON.parse` makes of a large text. The set is not complete: large regular
expressions, objects of `Temporal`, tables of WebAssembly and large results are not in it.

"not there" means that the program does not find what it needs. For what a candidate may lack
(`SharedArrayBuffer`, WebAssembly, `Intl`, `new Function`) the harness asks first, with a small use of it that has one
right result. If that does not come, it does not run the program, and what came instead stands beside "not there".
Either the engine lacks the thing; or the product has taken it away for safety, as `run` did with `new Function` and
`SharedArrayBuffer`, and GraalVM's policy for untrusted code with WebAssembly; or something simpler stands in its
place, as with secure-exec's `Intl`, which does not format as asked. The line then says nothing about a limit of
memory, and no figure stands there.

**Not among them**: a program that stays inside one function of the engine which does not look whether it has to stop
([#6](https://github.com/rifty-labs/isotape/issues/6)). isotape's run then ends in time, but with `shared-process` such a
program can cost the others in its process [their runs](../../docs/api.md#programs-that-do-not-stop).

Each runs 5 times with each candidate, each time in a new service, two services at work at a time. If the outcome was not
always the same, the table counts: "3 of 5: lost". The time limit is 2 seconds, and 60 for those
that fill memory and the one with the long array, so that a slow machine comes to their end before that limit. The
text is the same for all. Around it are two others: the **neighbour**'s program began earlier, waits for the service, and
goes on for 17 seconds after the hostile one has ended, because a damaged process may end later. The **next** program is
another tenant's small one, started right after.

- **no protection** is the same program run by the service like its own code. If it does not do there what its line
  says, the harness stops with an error, because then the line would prove nothing. The harness ends a service that
  takes more than 3 GiB or gives no answer for 150 seconds, and the table says so. Before that Node can come to the limit
  of its own heap, which it sets by the machine's memory, and end with `SIGABRT`; so can `vm`.
- "no limit of memory stopped it" stands where the process had grown by more than 512 MiB, and the end was the time limit or
  the largest table that V8 can make. A program that its time has ended can come to the 3 GiB on a faster machine.
- With quickjs-emscripten "out of memory" on the lines with large and with shared `ArrayBuffer`s is not the limit that was
  set, but the 2 GiB that its module can have at most. "QuickJSUnwrapError: null" is its engine without the memory for
  an error. With GraalVM the line with shared `ArrayBuffer`s ends at the 1024 MB that the tenant may have, not at the
  128 MiB of the program.
- Where a program was stopped with an error, such as `RangeError`, a program can catch it and go on. These do not.
- "stopped:" is followed by the candidate's own words; "its process ended" and "terminated by the timer" are said by
  the harness, in `apart.ts`, `candidates/deno.ts` and `candidates/worker-threads.ts`.
- The file and the port are the harness's. It looks at the port itself, and for a text that only this file holds. The
  program tries `require`, `import`, `process`, `fetch`, `WebSocket`, `Deno`, and the constructors of the global object,
  of its input, of the host object and of a host function. **That no way was found does not prove that there is none**:
  a hole in the engine is another matter. What stands behind the engine then is the column "it runs in". Linux says it
  of the process with the program in it: whether a filter on system calls holds for it, and whether it has namespaces of
  its own, which means that it does not see the machine's other processes.
- **An array longer than V8 can make** is a line about V8. The three with QuickJS and GraalVM have other engines. In
  QuickJS the text that the array is to be made from is over the memory limit already. With isotape's `shared-process`
  the neighbour is lost.
- **JSON of 90 MB**: with quickjs-wasi and `run` the text itself does not fit into the limit beside the parts it is made
  from, so there the line says nothing about parsing. With isotape's `shared-process` the neighbour is lost here, too:
  V8 does not stop inside `JSON.parse`. The process with the programs of all tenants ends when V8 has no memory left to go
  on (3 of 5 runs), or because the program has not stopped when it was told to (2 of 5), and the error of the neighbour
  says which. With isolated-vm, secure-exec and `worker_threads`, which run on V8, too, the process grew more, by 380 to
  630 MiB, and the neighbour finished. With Deno, on V8 as well, only the process of that one program ended.
- "stood still meanwhile" is an event loop that stopped for more than a second; with GraalVM, a thread that did not
  wake for so long. quickjs-wasi, quickjs-emscripten and `vm` run every program in the service's thread, so they stop
  the event loop on the other lines, too, but for less; on a slow machine more of them can say it.
- If something outside ends a process, most likely for want of memory, the harness stops with an error: that is no
  outcome of a candidate.
- **The process that grew most**: from before the neighbour's program until after the next one, so both are in it. A
  new process is counted from nothing. "Took more than 3 GiB" is a program that nothing had stopped until then. The
  harness ends only the process that took it. What the row says of the others is what came of that.
- With `run` nearly every name on the host object gives a function, also one that the service does not have. A program
  that calls such a one and does not wait for the answer fails (`RUN_DETACHED_BRIDGE_REQUEST`). The attempts with the
  constructors of a host function and of the host object do that, so they come last. All of them are made: `run` looks
  for such calls when the program has ended, and names the first.
- secure-exec: all tenants' VMs are in one process. Where a program ends that process, the call that ran it never
  comes back, nor does the neighbour's: "its call never came back" and "never finished". The error of a program that
  has reached the limit of the heap does not say so; "at its limit" comes from `onLimitWarning`.
- "its call never came back" says that the service had no answer 10 seconds after the time limit. The program can have
  ended long before, with its process.
- **unclear** stands before an end that the harness does not expect for that program, on the lines that fill
  memory before a stop while no process grew by more than 64 MiB, or by the time limit while none grew by more than 512,
  and before a call that never came back while no process ended or grew by more than 512 MiB. The program may never have
  started.
- With `worker_threads` a program can end the service's whole process, because V8 ends the process and not the thread
  where it finds no way on.

## Add a candidate

A file in `candidates/` with a function `open` (see `candidate.ts`), a line in `sides.ts`, the package with its exact
version in `package.json`, and the lock file made with `npm install --ignore-scripts`. Say above how its documentation
wants it used. It has to be maintained, meant for untrusted code, and run on a server without an account.

What is downloaded for the others stays in this folder: Node, the JDK and GraalVM's libraries in `.cache/`, with their
checksums in `setup.ts`; the packages in `node_modules/`, with theirs in `package-lock.json`. What candidates unpack or
compile while they run goes to `.cache/home/` and `.cache/tmp/`. isotape itself is built as always: Cargo puts its crates
and the prebuilt V8 where it puts them for every build, with the checksums in `Cargo.lock`, `setup.ts` and `.cargo/v8`. No install
script runs. None of these candidates needs one: isolated-vm brings its library built, and Deno's package has the program
in it.

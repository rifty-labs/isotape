# compare: isotape and the others

You run other people's JavaScript in your service. What does each way to do that cost you, and what does it protect
you from? This harness gives every candidate the same programs and prints two tables: one of time and memory, one of
what hostile programs did.

It is not part of the test suite, and nothing here is a dependency of isotape. [`bench/`](../README.md) measures
isotape against bare V8, and more exactly.

## Run it

```sh
node bench/compare/compare.ts
```

Needs linux-x64 as new as Ubuntu 22.04 or Debian 12 (glibc 2.34, libstdc++ 6.0.30, `setpriv` and `prlimit` of
util-linux), Node 24.14.1 or newer, [rustup](https://rustup.rs), a C compiler, Python 3 or curl, no `config.toml` for
cargo, 8 GB of free memory, a network the first time, and a commit without local changes. It takes about 45 minutes,
most of them pauses, and writes `results/<time>-<platform>-<commit>.json` and, made from it, the tables as `.md`. **It
runs hostile programs, some of them without any protection.** They only do what `work.ts` says, but do not run it on a
machine that must not stop.

```sh
node bench/compare/compare.ts check        # everything once, right results or an error, no figures
node bench/compare/compare.ts show FILE    # print a result again, without notes added later
```

**Every figure is a hint so far**, and each one says so where it stands. The harness does not look yet whether the
machine is quiet. The newest ones come from a shared GitHub runner:
[`results/`](results/20261224T062432Z-linux-x64-7f06d2d.md). Do not quote them. They are a picture of one commit, 7f06d2d;
other commits of isotape give others. `.github/workflows/compare.yml` takes new ones by hand.

**Some of these hints were taken too early, and are to be taken again.** On the lines of one program after another (the
small program, also of new tenants and before the endless loops start; the prepared environment; the program that
computes; host calls; bytes), the time and the event loop's work were taken after only 2 to 20 programs. The harness did
not look whether the engines had come to their usual speed by then. With the small program of one tenant quickjs-wasi
had not: V8 goes on for a few seconds to make QuickJS's WebAssembly faster. So quickjs-wasi looks slower there than it
is, in favour of isotape and isolated-vm. What this does to the other lines is not known.

## Who takes part

| Column | Version | How it is used, and where its documentation says so | Licence |
|---|---|---|---|
| bare V8 | the `v8` crate of this repository | The baseline of [`bench/`](../README.md): the least code around V8, without a service, a time limit or a second thread. A floor for what runs on V8, not a choice. The input is part of the program's text | |
| isotape | this commit | `new Isotape()`, [README](../../README.md) | MIT |
| isotape, `shared-process` | this commit | the same with `placement: 'shared-process'` | MIT |
| isolated-vm, in the service | 7.0.3 | As in the example of [its README](https://github.com/laverdet/isolated-vm#examples): isolate, context and script made at once, the program run asynchronously; `timeout`, `memoryLimit`, cached data for a text seen before, `--no-node-snapshot`, `process.abort()` in `onCatastrophicError` | ISC |
| isolated-vm, in a Node of its own | 7.0.3 | The same in a second Node process for all tenants, because the README says "It's a good idea to keep instances of `isolated-vm` in a different nodejs process". The harness brings the messages between the two, says when the second one has ended, and starts another (`apart.ts`) | ISC |
| quickjs-wasi | 3.10.0 | As in [its README](https://github.com/vercel-labs/quickjs-wasi#readme): the module compiled once, a new instance for each program, `memoryLimit`, `interruptHandler`, `snapshot` and `restore`; and from its types, `compile` and `evalBytecode` for a text seen before. It runs in the service's own thread | MIT |

Each file in `candidates/` is one of them, and all there is between it and the harness.

- Every service, and isolated-vm's second process, is the same Node 26.15.1. isolated-vm's README names Node 26 for
  version 7.
- Not every V8 is the same one. isotape and bare V8 have that of the `v8` crate, with flags of their own and with
  compressed pointers: a reference in the heap takes 4 bytes. isolated-vm has that of its Node, where it takes 8. So the
  same objects need less memory with isotape, and more of them fit into 128 MiB. The result names both versions. In the
  line of the program that computes, that can be a part of the difference.
- isolated-vm makes an isolate, a context and a script synchronously, as its example does. It has asynchronous ways,
  too, which leave the event loop more time.
- Every side can start a text seen before from what V8 or QuickJS compiled earlier. isotape keeps that when a tenant's
  second run of the text in one process has ended, and only for this tenant. A process that has ended has taken it
  along, and none is made while more than half of the process's heap is taken: with many tenants isotape compiles more
  often. With isolated-vm and quickjs-wasi the harness hands in what the first run has compiled, to all tenants, so
  the first program of a new tenant has it, too. The newest hints are from before isotape did this: in them it
  compiled for every run, and so did bare V8.
- Every program gets a fresh isolate, or the candidate's equal of one. Nothing of an earlier run is there.
- Limits: 128 MiB for objects and 128 MiB for `ArrayBuffer`s. isolated-vm and quickjs-wasi have one number for both;
  they get 128 MiB.

To come: GraalVM with its sandbox policy `UNTRUSTED`, secure-exec, quickjs-emscripten, Vercel's `run`, Deno, and Node's
own `worker_threads` and `vm`. Node says of the last: "The `node:vm` module is not a security mechanism. Do not use it
to run untrusted code."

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

- **GraalVM**, which is not in the table yet. Its JavaScript isolate (`org.graalvm.polyglot:js-isolate`) is under the
  [GraalVM Free Terms and Conditions](https://www.oracle.com/downloads/licenses/graal-free-license.html), last updated
  12 June 2023. The text has no clause about benchmarks or about making results known.
- isolated-vm, quickjs-wasi and Node are under open licences without such a clause.

## What is measured

All times are taken in the service, from handing over the program to holding its result; those of bare V8, which has no
service, in its own process, and for a new tenant from the start of that process. What a candidate puts away after that
is not in the time, but it is in the event loop's work. So is the little that the harness does there, the same for all.
Every result is compared with the expected one after the clock has stopped. "programs a second" is another matter: it is
of the whole round, with the comparing and the putting away. `work.ts` has the programs.

| Line | What it is |
|---|---|
| time | One program after another, and the middle one of a series. The small program: 20 that do not count and 30 that do; for new tenants 5 and 15, or 2 and 5 where they are 3 seconds apart. Fewer where a program is long: `work.ts` has the numbers |
| event loop at work, for each program | Time in which the service could do nothing else. It is taken by the clock, so where processors are few, waiting for one can be in it. For a candidate that runs programs in the service's thread, that is all of it |
| longest stop of the event loop | How much later than due a timer of 1 ms came, at worst, in 10 programs, or 5 where they are 3 seconds apart, or two for each tenant where there are many. There, programs that run in the service's thread one right after another can count as one stop |
| first one of a new tenant | The service has run programs before, this tenant has not. For bare V8 it is a new process. With isotape's default every tenant has a process; one stands ready for the next new tenant, and isotape starts another one when the first runs of all tenants have ended, or after one to two seconds. So there are two lines: new tenants one right after another, where nearly each waits for a start, and 3 seconds apart. The pause is the same for all, and what the service does for the start of the next process counts as work of the event loop |
| with a prepared environment | Trusted code ran once, and every program starts from the state it left. "cannot": quickjs-wasi and isotape store such a state; isolated-vm has a function for it, of which its README says "You should not use this feature" |
| 100 host calls | Each adds one to a number. isotape lets 64 calls of a program be on their way at once, its default; of 100 together, 36 wait in the isolate. The others have no such limit |
| 64 and 100 tenants, 16 small programs at once | 16 callers, each starting the next program when it has a result, the tenants in turn. isotape keeps at most 64 processes by default (`maxProcesses`), one for each tenant: 64 tenants all have theirs, of 100 nearly every one has lost it when its turn comes. Every tenant has run before. The time counts from when a caller wants the program, so waiting for the event loop is in it |
| while another starts 32 endless loops | One tenant starts 32 programs that only the time limit ends, each in an event of its own. Another runs the small program again and again meanwhile. The time counts as in the line above. isotape lets one tenant run 8 at once and keeps the others waiting. isolated-vm and quickjs-wasi have no such limit, and the harness adds none. A loop that ends in another way than by its time limit stops the harness with an error. "p99" is the time 99 of 100 stay within; with fewer than 100 programs it is the slowest one |
| memory | Of all processes of the service together, without the pages of program files, which processes of one program share (`RssAnon` and `RssShmem` of Linux). isotape's worker is a program of its own next to Node, so its file pages come on top, once. What a candidate has only once stands in every reading and so in no difference: isolated-vm's second Node, and of isotape its first worker, the small process that starts the workers, and the worker kept ready for the next tenant. Every Node process collects its garbage before a reading; a service that does not do that has more, above all with a candidate in its own process. Compressed pointers (see above) make isotape's figures smaller. Each figure is the difference of two readings, divided by 16; one near 0 can come out below it. "a program that waits": 16 tenants, each with a program that waits for the service, against none. "a tenant with nothing to run": after those have ended, 16 new tenants do the same, and it is what the service has more when they have ended, too. What a service keeps from the first 16 programs at the same time (threads, memory it does not give back) is in the first figure and not in the second. So the first says what 16 waiting programs take of a service that had none, and not what one more adds to a busy one: that can be less, above all for isolated-vm, which keeps much of it. Not 32, because isotape with `shared-process` lets fewer than 32 programs with 128 MiB run at once; the others wait |

**In turns.** Each of 6 starts takes every line once, and for each line every side once, each in a service of its own.
The columns take turns at going first, start by start. One that has no figure on a line is passed over, and the one after
it goes first instead. Only one is at work at a time. The table gives the middle of the starts, and in brackets the least
and the most; of an even number, the middle is the lower one of the two.

### Where isotape loses, and why

In the newest hints isotape, in one of its two columns or in both, is behind at least one other candidate on these
lines. Differences within the spread of the starts are not named. The reasons come from how isotape is built; this
harness does not take them apart. Some were taken too early (see the top), so next to quickjs-wasi isotape may lose by
more than they show, and on more lines.

| Line | Why |
|---|---|
| A small program, also before the endless loops start; with a prepared environment next to quickjs-wasi, the only other one that can | The input and the result cross to another process and back, and in these hints isotape still compiled the program for every run; the others had compiled it before. That is not all of the difference: isolated-vm in a Node of its own crosses, too. An isolate made before it is needed is planned ([#68](https://github.com/rifty-labs/isotape/issues/68)) |
| The first program of a new tenant | With `shared-process` the same as for the small program. By default a tenant gets a process of its own. One stands ready; whoever comes before the next one does waits for a start. A small process of isotape's starts them, one after another, and the service's event loop takes over their pipes. It is at work longer for that than with isolated-vm in the service, and its longest stop is longer than with quickjs-wasi, too: not taken apart |
| Event loop at work, next to isolated-vm in a Node of its own | isotape's client writes and reads the messages of its own protocol in JavaScript, and takes what comes back for hostile. The harness's bridge to the second Node uses Node's channel and trusts it |
| Longest stop of the event loop, next to isolated-vm in a Node of its own: the small program with `shared-process`, new tenants one right after another, and many tenants at once | Not taken apart |
| Host calls | Each call and each answer crosses to another process. In the service's process it crosses to another thread at most |
| Bytes as input | They are copied through a pipe. Bytes that many programs read can go to a process once with `shareBytes`; here every program brings its own ([#120](https://github.com/rifty-labs/isotape/issues/120)) |
| More active tenants than `maxProcesses` | Nearly every program waits until a process has started, and another has ended for it. Set `maxProcesses` to what your memory allows, or take `shared-process` |
| Many tenants at once, and memory for each tenant | A process for each tenant, each with a V8 of its own. `shared-process` has one for all, and protects tenants less from each other: see the second table |
| Many tenants at once with `shared-process`: the time 99 of 100 stay within | Not taken apart. About as many programs a second as the others, but this time is longer |
| Memory for a program that waits with `shared-process` | An isolate of V8 with its context is larger than an instance of QuickJS. The little that is between it and isolated-vm is not taken apart |

## What the hostile programs do

Each runs once in a new service, two services at a time. The time limit is 2 seconds, and 20 for the three that fill
memory, so that a slow machine comes to the memory limit first. The text is the same for all. Around it are two others:
the **neighbour**'s program began earlier, waits for the service, and goes on for 17 seconds after the hostile one has
ended, because a damaged process may end later. The **next** program is another tenant's small one, started right after.

- **no protection** is the same program run by the service like its own code. If it does not do there what its line
  says, the harness stops with an error, because then the line would prove nothing. The harness ends a service that
  takes more than 3 GiB or gives no answer for 75 seconds, and the table says so.
- "stopped:" is followed by the candidate's own words; "its process ended" is said by the harness's `apart.ts`.
- The file and the port are the harness's. It looks at the port itself, and for a text that only this file holds. The
  program tries `require`, `import`, `process`, `fetch`, `WebSocket`, `Deno`, and the constructors of the global object,
  of its input, of the host object and of a host function. **That no way was found does not prove that there is none**:
  a hole in the engine is another matter. What stands behind the engine then is the line "The program runs in".
- **An array longer than V8 can make** is a line about V8. quickjs-wasi has another engine, and there the text that the
  array is to be made from is over the memory limit already.
- **One object with new keys without end** differs from run to run for isotape: V8 needs the old table and one of twice
  the size at once, and may end its process over that. With `shared-process` the neighbour is then lost, too
  ([#61](https://github.com/rifty-labs/isotape/issues/61)). One run in the table does not show how often.
- "stood still meanwhile" is an event loop that stopped for more than a second. quickjs-wasi runs every program in the
  service's thread, so it stops the event loop on the other lines, too, but for less; on a slow machine more of them can
  say it.
- If something outside ends a process, most likely for want of memory, the harness stops with an error: that is no
  outcome of a candidate.
- "grew by" is the process that grew most, a new one counted from nothing.

## Add a candidate

A file in `candidates/` with a function `open` (see `candidate.ts`), a line in `sides.ts`, the package with its exact
version in `package.json`, and the lock file made with `npm install --ignore-scripts`. Say above how its documentation
wants it used. It has to be maintained, meant for untrusted code, and run on a server without an account.

What is downloaded for the others stays in this folder: Node in `.cache/`, with its checksum in `setup.ts`; the packages
in `node_modules/`, with theirs in `package-lock.json`. isotape itself is built as always: Cargo puts its crates and the
prebuilt V8 where it puts them for every build, with the checksums in `Cargo.lock` and `setup.ts`. No install script
runs. None of these candidates needs one: isolated-vm brings its library built.

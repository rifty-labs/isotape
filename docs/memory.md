# Memory and cost, and why a run ended

You do not need this file to use isotape. Read it when you tune memory, or look for the cause of a `'memory'`, a
`'process-memory'` or a `'lost'` that [the reference](api.md#results) does not explain. How much to plan for, with the
table, is under [Memory to plan for](api.md#memory-to-plan-for) there. What one tenant can do to another is in
[neighbours.md](neighbours.md).

Why a run ended: [`'memory'`](#why-did-a-run-end-with-memory) ·
[`'process-memory'`](#why-did-a-run-end-with-process-memory) · [`'lost'`](#why-did-a-run-end-with-lost)

What there is, and how it is counted: [the sum for one process](#what-is-in-the-sum-for-one-process) · [all processes
together](#what-can-all-processes-together-take) · [`maxProcesses`](#how-do-i-choose-maxprocesses) · [your
service](#what-does-your-service-hold) · [threads](#how-many-processes-and-threads-can-there-be) · [open
files](#how-many-files-does-isotape-open) · [heaps](#how-are-heaps-counted) ·
[garbage](#when-does-what-a-program-has-dropped-go) · [buffers](#how-are-buffers-counted) ·
[mappings](#how-many-mappings-can-a-process-have) · [working
memory](#what-is-working-memory) · [machine code](#who-gets-the-room-for-machine-code) · [small
blocks](#what-are-the-small-blocks-that-threads-keep) · [what ended programs
leave](#what-stays-when-a-program-has-ended)

What isotape does, and what it costs: [the bound of a process](#how-does-isotape-hold-the-bound-of-a-process) ·
[isolates made ahead](#what-does-an-isolate-made-ahead-take) · [prepared
environments](#what-does-a-prepared-environment-take) · [environments that stay
loaded](#how-does-an-environment-stay-loaded) · [`cacheDirectory`](#what-does-cachedirectory-cost) · [compiled
forms](#when-is-a-compiled-form-made) · [a run in detail](#what-does-a-run-cost-in-detail) · [large
bytes](#where-do-large-bytes-lie) · [when the machine is short](#what-happens-when-the-machine-runs-out-of-memory)

## Why did a run end with `'memory'`?

**Short:** nearly always the program filled its own `heapMiB`, or held more than 256 MiB of V8's working memory. In rare
cases others in its process had a part in it, and a repeat may succeed.

### The program's own doing

- **A program cannot use all of `heapMiB`.** An eighth of it, at most 16 MiB, is only for new objects. What a program
  holds at one time has to fit the rest, and V8 counts that in whole pages of 256 KiB, half empty ones too. With the
  default, about 108 MiB of small objects fit. Objects of about 30 to 128 KiB, such as long strings, can leave up to
  half of each page empty, and then only half as much fits. Just below what fits, the same program may end with
  `'memory'` in one run and not in the next.
- **One large value needs its whole size at once.** A single string or array that does not fit beside what the program
  already holds ends the run with `'memory'`, also if the program would drop it at once. With the default `heapMiB` of
  128 the largest text a program can keep has about 110 million characters, or 55 million if one of them is outside
  Latin-1. What grows is copied into a larger place, and needs the old one and the new one at the same time: a `Map` of
  numbers has room for 4 million entries. With a large `heapMiB` a bound of V8's own can come first, such as 16 million
  entries for a `Map`: that is a `RangeError`, and the run goes on.
- **A `WebAssembly.Table` of functions needs two such pieces at once,** 4 and 12 bytes for each of its places, also for
  empty ones. When V8 needs larger ones, it mostly doubles them, and can have both old ones and both new ones at the same time.
  The largest that V8 makes has ten million places, so it takes 160 MB, which is 153 MiB. A table of other values
  (`externref`) has only the piece with 4 bytes for each.
- A program that goes on adding to an object, an array or a `Map` ends with `'memory'` too, if not one of its time
  limits comes first, and mostly its process keeps running. The process ends if its other programs need the room that
  the larger place takes, or if the program takes too long to stop, see the next point. Then the others in it have 10
  seconds to finish.
- The end needs time: V8 may collect all garbage of the full heap twice before the program sees that it is stopped, and
  if that takes more than 5 seconds, the process ends. In `'shared-process'` it is one second, see
  [there](neighbours.md#by-a-program-that-does-not-stop). In our tests, all with 5 seconds, no process was lost with a
  `heapMiB` of up to 1024 on a machine with nothing else to do, and some were with 2048.
- **With a small part of a processor, such as `cpu: 200m` in Kubernetes, a full heap can cost the process.** The 5
  seconds above are real time, and collecting the garbage takes five times as long there. In our tests with a fifth of a
  processor that happened to an object with number keys at the default `heapMiB`, and to more kinds of programs at 256
  and 512. The run still ends with `'memory'`. The last line of the process says `did-not-stop`, and the next run gets
  another process. In `'shared-process'` the time is one second, so it happens sooner, and the other runs in the process
  have 10 seconds to finish. A larger part of a processor helps, and mostly a smaller `heapMiB`: there is less to
  collect.
- **It needed much [working memory](#what-is-working-memory).** Some things can surprise you. One is a single function
  that is very large and runs often. V8 takes four times the memory to compile one twice the size. A generated function
  with 500 variables and as many `if`s took 160 MiB, and one with 1000 more than is allowed. Split such a function.
  Large JSON is another: one array of more than about 8 million texts or objects in one `JSON.parse`, or more than about
  125 MB of text from one `JSON.stringify`, passes the bound, because V8 holds a list twice while it grows. Do it in
  parts. A third is very many [objects of `Temporal`](#what-do-objects-of-temporal-take) kept at a time.
- **An answer of yours was too large for it.** An answer whose bytes do not fit `buffersMiB` makes only that call
  reject; one that does not fit `heapMiB` ends the run.

### A large JSON text

**Short:** parse it in parts, or give the run a larger `heapMiB`. The text and all values made of it have to fit into
the heap at the same time.

V8 does not look whether it has to stop before a `JSON.parse` is over. If the values pass the limit by a little, the run
ends with `'memory'` and nothing else happens. If they pass it by more, the run ends with `'memory'` too, and [its
process ends with it](api.md#programs-that-do-not-stop).

What that means for a list of small objects of 85 characters each, with nothing else in the program:

| Text | `heapMiB` | What happened |
|---|---|---|
| 51 MB | 128, the default | it went well |
| 68 MB | 128 | `'memory'` |
| 85 MB | 128 | `'memory'`, and the process ended |
| 102 MB | 128 | `'memory'`, and the process ended |
| 102 MB | 256 | it went well |

It depends on what is in the text. Lists of 1000 numbers of one digit take more room than their text: 40 MB of them went
well with 128, and 56 MB ended the process.

### Others had a part in it

They can be programs that have ended, too.

- **Kinds of functions in WebAssembly.** What V8 keeps of ended programs for `Intl` and for WebAssembly is charged to no
  other run, with two exceptions: this one and the next. V8 has one list of the kinds of functions that WebAssembly
  modules import, for the whole process, and when it is full it makes a longer one. The run that adds the next kind is
  charged for all of that until it ends, 100 MiB or more once programs have imported millions of kinds, and never more
  than [128](neighbours.md#by-programs-that-work-together). If it needs much working memory itself, it can end with
  `'memory'` for what other programs did, and passes if you repeat it.
- **Types that programs left** can take [about 1 MiB](api.md#webassembly) from the heap of a program that uses
  WebAssembly and has hardly any left.
- **Machine code.** Others hold so much of [the room for it](#who-gets-the-room-for-machine-code) that a regular
  expression, or a function that a WebAssembly module exports, finds none for its own.
- **Large strings and arrays.** Those of the program took more than its part of the heaps, and the others needed [the
  rest](#how-are-heaps-counted), or there was no place left that is large enough between what all of them have.
- **No place in the 4 GiB,** though the program is within its part.

**About the last of these.** All heaps of a process [share 4 GiB](#how-are-heaps-counted). isotape counts these parts,
but does not set the place aside. The more is in use, the likelier this is:

- *What is free is in small pieces*, too small for the next string or array of the program. One of 100 MiB meets that
  sooner than one of 8, but we have seen it with 8 too, with 2.5 of the 4 GiB in use. A run begins beside others only if
  there is [a piece large enough for it](neighbours.md#for-room-in-the-heaps-because-of-a-program-that-goes-on), but
  that can change later.
- *Others take more than their parts* where isotape cannot refuse it: many that are stopped at the same moment and need
  [a little more](#how-are-heaps-counted) for that, many whose garbage V8 collects at the same moment, or one with a
  very large heap. Those in the middle need not have been stopped: V8 collects by itself when a program needs room, and
  moves objects to new pages for that before the old ones are free.

The program then ends at once, and its process takes no new runs. The others there have 10 seconds to finish, but for
[some cases](neighbours.md#by-programs-that-work-together), and those that do not are `'lost'`. Fewer programs at once
(`maxRuns` or `maxRunsPerTenant`) or a smaller `heapMiB` make it rarer, and so does `slice` instead of making a large
array shorter. In `'shared-process'` one tenant can do this to the others: use the default placement where that must not
be.

## Why did a run end with `'process-memory'`?

**Short:** the programs of a process share four bounds, and together they had passed one of them. The
[reference](api.md#a-run-that-was-stopped-for-its-process) says what to do for each value of `alone`.

- **[Working memory of V8](#what-is-working-memory):** 2 GiB.
- **[Machine code](#who-gets-the-room-for-machine-code):** 512 MiB on x64, 256 MiB on arm64, and only an eighth of it
  was still free.
- **[All memory of the process](#how-does-isotape-hold-the-bound-of-a-process):** the sum for the runs that it had at
  that moment.
- **[Addresses](#how-are-buffers-counted):** 13 of the 16 GiB that V8's own blocks and buffers of up to 960 KiB lie in.

## Why did a run end with `'lost'`?

**Short:** its process ended under it. Look at `alone` first, then at `reason`: [the
reference](api.md#a-run-that-was-lost) has both. This is what can stand behind it.

- **A program did not stop when told,** or took too much in one step, so that V8 could only be stopped with the whole
  process. The program's own run reports its limit, and the others had 10 seconds to finish, but for [some
  cases](neighbours.md#by-programs-that-work-together). Which programs do that: [Programs that do not
  stop](api.md#programs-that-do-not-stop), and the next points.
- **Memory limits are checked as memory is taken.** Some work of V8 cannot be stopped half way, such as `JSON.parse` of
  [a text whose values do not fit into the heap](#a-large-json-text), or making a WebAssembly instance that has three
  tables of functions with ten million places each. If it passes the limit and does not come to its end soon after, V8 has no way to stop
  the program alone. The run still reports `'memory'`, and its process ends the same way.
- The same goes for modules that export names from one another in a chain of ten thousand and more: V8 follows such a
  chain until its stack is full. A module that imports the next one in a chain that long gets a `RangeError`.
- The process can also be given up before the 5 seconds are over that a stopped program has: if a stopped program goes
  on taking memory, has more than its part, and the others in the process could soon find less than their `heapMiB`. If
  there is still room for that, V8 first collects all of its garbage, once, and that can be enough. If the program takes
  too much all the same, or does so again, the process takes no new runs from that moment, and the others in it have 10
  seconds to finish. The same happens to a program that was stopped and goes on making large strings or arrays, once
  they come to 1 GiB over its limit, whoever needs the room. There is no fixed figure for how far one program can pass
  its own limit. What holds is [the bound of the whole process](api.md#a-whole-process-has-a-bound).
- **Past 3 GiB of [working memory](#what-is-working-memory) in all, a program that was told to stop cannot go on** if it
  asks for more, and the process ends the same way (64 MiB later if it asks for small pieces). Here everything counts
  that is still held, but for [some pages for objects of `Temporal`](#what-do-objects-of-temporal-take). It does not
  matter why the program was told: for memory, for its time or by your cancel. That stays the reason its run reports.
  [What V8 cannot stop](#past-3-gib-of-working-memory) is an exception.
- Some of V8's functions do not stop when told. A program that takes more than 512 MiB of working memory (576 if it does
  so in small pieces or while V8 collects garbage, and 896 while V8 makes a WebAssembly instance, or collects garbage
  after the program has begun to make one) inside one of them cannot go on. Nor can one that still has more than 576
  once its instance has been made, if it asks for more before it has stopped. Neither needs 3 GiB in all. Its run
  reports `'memory'`, unless it had been stopped for another reason before, and its process ends the same way in any
  case.
- **A full heap beside others.** When a program is stopped, V8 often needs a few pieces more until the program sees
  that. If all its garbage is collected and that is not enough, it gets a tenth of its part of the heaps (`heapMiB` and
  48 MiB) on top, once and at most 16 MiB, **but only if that much is free**, with 128 MiB to spare: isotape keeps
  nothing back for it. An array or a `Map` that grows without end can need far more, because its next size is one piece,
  which can be larger than all the program may have. **One program at a time gets that: up to 256 MiB past its part.**
  What V8 has open for itself and a small [isolate made ahead](#what-does-an-isolate-made-ahead-take) come off that, 2
  to 26 MiB. So does what V8 keeps for a moment when other programs collect garbage. isotape has V8 give that back just
  before the last try, but not if that would have to [wait for the modules of
  others](neighbours.md#by-functions-of-webassembly-in-shared-process). And if they collect more right then, it can still be too little. In our tests beside programs that
  did nothing but that, or ended one after the other, it was so about once in a hundred times. Others that need the room then [wait for their
  turn](neighbours.md#by-large-strings-and-arrays-in-shared-process), for at most 3 seconds each. In [the bound of the whole process](api.md#a-whole-process-has-a-bound) all of this is part of
  the 512 MiB for all else.

  If a program needs more than that, or its turn comes too late, and the other programs have the rest of the 4 GiB, V8
  cannot go on. Then the program can only be stopped together with its process, which ends the same way. In our tests an
  array of numbers that grows without end needed more with a `heapMiB` of 600 and above, and fifty that grow in turn
  with 768. A `Map` with 256 and an array with 512 did not. Many that grow in turn can also end so where nobody else needs
  the room: after a stop V8 gets no higher limit once that would be more than the turn gives.
- **The machine or the container ran out of memory:** see [below](#what-happens-when-the-machine-runs-out-of-memory).
- **The process had more [threads](#how-many-processes-and-threads-can-there-be)** than isotape ever starts there.
- **An environment with large objects can cost a process.** Programs can leave the memory for heaps so full of holes
  that a large object finds no place. A run that comes then [goes to another
  process](neighbours.md#for-room-in-the-heaps-because-of-a-program-that-goes-on). But if the last large piece goes just
  while a run from an environment begins, it rejects `ISOTAPE_INPUT_TOO_LARGE` before its code begins, and its process
  takes no more runs. The other runs there have 10 seconds to finish. An isolate made ahead has to go as soon as it is
  in the last place of 1 GiB. But like any run it can leave a hole where it was, so in heaps already full of holes a
  very large object of a neighbour may find no place because of it later. With
  [`keepReady: 'nothing'`](api.md#processes-and-keepready) there is no such isolate, and no such hole. If programs fill
  the heaps just while an environment is loaded ahead, that can end the process in the same way. No run fails by it at
  once, and those in the process have the same 10 seconds.
- **So can an empty isolate, if V8 finds no place for it in the 4 GiB that all heaps share.** That is rare. Runs without
  an environment begin with one, and a process also makes one now and then so that V8 gives back memory. If it fails,
  the process takes no more runs, and those in it have 10 seconds to finish. Runs that had not begun go to another
  process. If the memory was to be given back for a program that is running, that program ends with `'memory'`. The
  process can end at once, and the runs in it are `'lost'` then, if the system itself refuses V8 memory or addresses for
  an isolate, or if no other run is at work in the process.

### Past 3 GiB of working memory

V8 cannot stop while it collects garbage, or makes a WebAssembly module or instance. A program that was in the middle of
that when it was told to stop may finish it, and a collection of garbage also if it begins later. What the program may
hold in all until then has a bound:

- 576 MiB as a rule;
- for a module what it had before, what isotape has foreseen for the module and 64 MiB, if that is less than 576;
- 896 MiB for an instance, and for a collection of garbage once the program has begun to make an instance.

So with many such programs at once all together can have more than 3 GiB. That counts toward [the bound of the whole
process](api.md#a-whole-process-has-a-bound), which does not grow for it: if it is too much, programs end with
`'process-memory'`. After it was told to stop, a program can make no new module, instance or tag: it gets a
`RangeError`.

Past 3 GiB it can also happen that the other programs in the process do not get their 10 seconds to finish and end as
`'lost'`.

## What is in the sum for one process?

**Short:** the [table](api.md#memory-to-plan-for) adds up the most that the runs may take, and what you give the process
comes on top. The same sum is [the bound](#how-does-isotape-hold-the-bound-of-a-process) that isotape holds the process
to.

A run counts from when the process gets it until its end has gone out to your service, and longer if it [does not
stop](api.md#programs-that-do-not-stop), if its [compiled form](api.md#calling-the-same-function-many-times) is being
made, or if it held much and that [is not free yet](#when-is-the-place-of-a-run-free-again). Only the sum counts, not
each line of the table: while other programs leave room, the heaps can take more than theirs, up to 4 GiB for all in the
process: by a very long string or array, or by [many large ones](#how-are-heaps-counted). Two lines of the table have a
bound of their own besides. Of working memory programs are stopped at 2 GiB, and past 3 the process
[ends](#why-did-a-run-end-with-lost) as soon as one of those asks for more, unless V8 is at something that it [cannot
stop](#past-3-gib-of-working-memory). While V8 makes a WebAssembly instance, and in collections after that, a hostile
program can have 320 MiB more than its 576. It is told to stop then, but what it holds is there until it has. The bound
of the process does not grow with that. For machine code programs are stopped when [little of its
room](#who-gets-the-room-for-machine-code) is free.

To this add what you give the process: the texts and prepared states it keeps, with their compiled forms, its shared
bytes, in full for each run that gets them, and the environment that it keeps [loaded for the next
run](api.md#what-a-run-costs), with its `ArrayBuffer`s: none with
[`keepReady: 'nothing'`](api.md#processes-and-keepready), at most 64 MiB with `'auto'`, and with `'everything'` up to
360 MiB and the `ArrayBuffer`s. The bound grows by as much, so no run ends for these. What V8 needs beside a loaded
environment is in the line for working memory.

What has no line of its own in the table takes room from the others: what ended programs have [left in
V8](#what-stays-when-a-program-has-ended), answers on their way to programs, and small blocks that threads keep after
their run, which are few unless a program sets out to fill them. Without an environment the isolate made ahead takes 1
to 3 MB, for no tenant. V8 keeps the heaps of programs that have ended for about half a minute, with those of the runs
at most 4 GiB. When the process comes near its bound, isotape has V8 give them back at once. Once for all processes
together come the 256 MiB for [large bytes](api.md#large-bytes).

Honest programs take far less: the last four lines of the table are mostly there for hostile ones. The process can pass
the sum by what programs take between two [looks](#how-does-isotape-hold-the-bound-of-a-process) at it, a few times a
second and more often near the sum, and until they have stopped. A hostile tenant can keep it above for [some
seconds](#how-far-can-a-process-be-above-it), by some 512 MiB, in `'shared-process'` by 256. In [one
case](#how-far-can-a-process-be-above-it) a tenant can keep it above for as long as it likes, and we know no bound for
how much.

## What can all processes together take?

**Short:** in `'shared-process'`, once the tenants have processes of their own, up to
`(maxRuns + 1) × (heapMiB + buffersMiB + 1.8 GiB)`, which takes a hostile program in each process: 66 GiB with the
defaults, 10 GiB with a `maxRuns` of 4. Honest programs take far less. In both placements many hostile tenants [can take
more](#how-many-processes-and-programs-can-there-be-when-somebody-attacks), with programs that do not stop. A small
`maxProcesses` alone bounds none of this.

All processes together: programs hold at most `maxRuns × (heapMiB + buffersMiB)` in their heaps and buffers, with the
defaults 32 × 256 MiB = 8 GiB.

On top come:

- each worker process itself, idle ones included;
- the source texts it [keeps](api.md#calling-the-same-function-many-times), with their compiled forms up to five times
  the space the texts count for, and those of the runs at work;
- for each tenant one run that has ended, whose heap and buffers stay until its compiled forms are made;
- programs that have ended and whose memory is still being given back. One that holds 16 MiB or more [keeps the
  place](#when-is-the-place-of-a-run-free-again) of its run until then, so these are at most `maxRunsPerTenant` for each
  tenant, together with its runs. A smaller one does not, and is gone within some milliseconds;
- answers of host functions that a program has not taken yet, because it computes, up to 4 MiB and one answer for each
  run;
- the output a run has collected and the values it is sending, up to `2 × (outputBytes + valueBytes)`: arguments can be
  on their way while the program sends its result, and the message with that has a copy of the output. While a message
  is copied to a larger place, which takes a moment, the old one is there too, up to `valueBytes` more;
- the rest of a message whose large `Uint8Array` the program keeps, up to a sixteenth of that;
- all shared bytes that a process has used, until you have released them and the last run that needs them has ended, so
  for a while the old and the new table if you replace one;
- the shared bytes that runs write to, up to `byteLength` for each handle in each run, in whole memory pages;
- the working memory of V8, up to 576 MiB for a program, in one case [896](#past-3-gib-of-working-memory), and rarely
  more than a few;
- small blocks that were [freed and are kept](#what-are-the-small-blocks-that-threads-keep), usually well below 1 MiB
  for a program;
- the margin by which a program can pass its [limits](api.md#limits);
- all that a program which does not stop still holds after its run has ended, working memory and shared bytes too, also
  released ones, for [15 seconds at most](api.md#programs-that-do-not-stop);
- the [prepared states](api.md#prepared-environment);
- on Linux up to 256 MiB in `/dev/shm`, for [large bytes](#where-do-large-bytes-lie) on their way to programs.

An example: every run gets one handle of 64 MiB. Your service holds 64 MiB, each of 64 processes a copy, together 4 GiB,
and 16 GiB with 256 processes; and if 32 programs at once write all over it, that is 2 GiB more, on top of the 8 GiB.
isotape does not bound this: you choose what you share.

### Why does a small `maxProcesses` not bound it?

**A small `maxProcesses` does not bound what hostile programs can take.** A process that takes no more programs stays
until its last run has ended, and a new one starts beside it, see [Processes](api.md#processes-and-keepready). Each such
process needs a run that is still going on, so one tenant can keep up to `maxRunsPerTenant` of them, and all tenants
together `maxRuns`. Each comes with all that this section names: the process itself, its own copy of the shared bytes,
and its working memory, up to the bound of [one process](api.md#a-whole-process-has-a-bound).

**In `'shared-process'` it does not bound the processes of honest tenants either:** if a process of all has come past
its bound, the runs of each tenant that was in it have [processes of their
own](neighbours.md#by-the-memory-of-the-process) for a while, one for each run. A hostile tenant that comes under new
names can bring that about for all tenants. Then there are up to `maxRuns + 1` processes, whatever `maxProcesses` says.
Each has a single run, and so, but for [moments](#how-far-can-a-process-be-above-it), at most what the
[table](api.md#memory-to-plan-for) has for one: `heapMiB` + `buffersMiB` + 1.8 GiB, 2.0 GiB with the defaults, and its
copy of the shared bytes. So all together take up to `(maxRuns + 1) × (heapMiB + buffersMiB + 1.8 GiB)`: with the
default `maxRuns` of 32 that is 66 GiB, with 4 it is 10 GiB. The 1.8 GiB are for the default `outputBytes` and
`valueBytes`: add twice what you raise them by. It takes a hostile program in each process to reach that sum. For an
honest one count `heapMiB` + `buffersMiB`, the process itself, and the working memory it needs, as a rule far below 100
MiB. Programs that do not stop are not in this sum: [with them it can be
more](#how-many-processes-and-programs-can-there-be-when-somebody-attacks).

**A program that [does not stop](api.md#programs-that-do-not-stop) counts toward `maxRunsPerTenant` until it is gone,**
but not toward `maxRuns`, or one tenant could keep all others waiting. The same goes for a run that has ended and after
which a [compiled form](api.md#calling-the-same-function-many-times) is being made, or whose memory [is still being
given back](#when-is-the-place-of-a-run-free-again). So a tenant never has more than `maxRunsPerTenant` programs in
memory, but for small ones that are about to be gone, and all together can have more than `maxRuns`.

### How many processes and programs can there be when somebody attacks?

With the default `maxRuns`, `maxRunsPerTenant` and limits, and so 256 MiB for a program. One process more comes on top
where there is a [spare one](api.md#processes-and-keepready). Mostly it is empty. But while a process that was driven
out for it ends, that is the one more, with up to `maxRunsPerTenant` programs that do not stop:

| Who attacks | Worker processes that exist with `maxProcesses: 1` | with 64, 128 or 256 | Hostile programs in memory at once |
|---|---|---|---|
| nobody | 1, those that are [worn out](neighbours.md#can-a-tenant-wear-out-processes) or have had 50,000 tenants, until their runs have ended, and one for each run that found [no room](neighbours.md#for-room-in-the-heaps-because-of-a-program-that-goes-on) beside programs with large strings and arrays; with `'shared-process'` also one for each run of a tenant that has left the most in one of these, was in one [past its bound](neighbours.md#by-the-memory-of-the-process), or had a program that [did not stop](neighbours.md#by-a-program-that-does-not-stop) | up to 64, 128 or 256 | none. All others are at most 32, the maximum of `maxRuns`: 8 GiB |
| one tenant | up to 9; with `'shared-process'` up to 33, because runs of the others get [their own](neighbours.md#for-room-in-the-heaps-because-of-a-program-that-goes-on) while its programs take their room | up to 64, 128 or 256 | up to 8: 2 GiB. The others may have 32 beside them |
| many tenants | up to 33 | up to 64, 128 or 256 | up to 8 for each: 2 GiB. All together up to 264 with `maxProcesses: 1`, which is 66 GiB; 512 with 64, 128 GiB; 1,024 with 128, 256 GiB; 2,048 with 256, 512 GiB. With `'shared-process'` up to 450 with any of these, 113 GiB |

Not in this table: programs that have ended, and whose compiled form is being made or whose memory is being given back.
That is usually far below a second for each. In `'shared-process'` these can be up to 10 more in a process while forms
are made, each of another tenant, and while memory is given back as many as had their heaps there. So for moments there
can be more than 450.

The programs that do not stop are gone [about 15 seconds](api.md#programs-that-do-not-stop) later, but a tenant can
bring new ones. These are the highest counts the rules allow; the last ones take 33 hostile tenants or more. If you run
hostile code, lower `maxRuns`, `maxRunsPerTenant` and the limits of the runs to what your machine has, do not let one
customer come under many names, and give the service a memory limit of its own, such as that of a container.

## How do I choose `maxProcesses`?

**Short:** as many as you have tenants that are active within `idleProcessMs`, and at least `maxRuns`, if that fits into
your memory. [Is it too small?](api.md#is-maxprocesses-too-small) says how to see that from `counts()`.

- **What follows is for a `maxProcesses` of at least `maxRuns`, as by default.** With fewer, programs of different
  tenants also wait for each other to end, and with `'shared-process'` for room in the heap, which `counts()` does not
  show. Then raise it to `maxRuns` first, if you have the memory.
- **With less than one process ended for others for each ten runs,** which is [our
  line](api.md#is-maxprocesses-too-small), some can still wait. `runs` counts those of all tenants, so one with very
  many runs makes the share small while nearly each run of the others waits for a start. And up to `maxRunsPerTenant`
  runs of a tenant that come together wait for the same one. So look also at the `usage.waitedMs` of tenants with few
  runs.
- **Raising it helps only with tenants that come back within `idleProcessMs`.** If most of yours send one run and never
  another, each needs a start anyway. The same goes for a customer who comes under ever new names: that raises
  `processesEndedForOthers` too, and no `maxProcesses` is large enough for it. So can a single tenant, if its programs
  [do not stop](api.md#programs-that-do-not-stop), [wear out](neighbours.md#can-a-tenant-wear-out-processes) their
  process or leave [no room](neighbours.md#for-room-in-the-heaps-because-of-a-program-that-goes-on) in it while other
  runs of it go on: it then has several processes.
- **`processesStarted` less `processesEndedForOthers`** is how many are still there or ended for any other reason: idle
  for `idleProcessMs`, crashed, worn out, never up, ended because of a program that did not stop, there for a single run
  that had no room elsewhere, or a spare one whose [environment](api.md#an-environment-that-stays-loaded) nobody came
  for. If that goes on growing with the runs, a larger `maxProcesses` does not help, unless the reason is the last one:
  with more places fewer tenants need a new process, and so fewer spare ones end. And a longer `idleProcessMs` helps
  only if your tenants pause for longer than that.
- **With `'shared-process'`** the tenants share processes, so `processesEndedForOthers` stays near 0. `processesStarted`
  grows there for the reasons of the point before, and the numbers do not tell which it is. One of them is that a
  process of all has come past [its bound](api.md#a-whole-process-has-a-bound): then each run of the tenants that were
  in it starts [a process of its own](neighbours.md#by-the-memory-of-the-process) for a while.

What each place costs:

- **An idle process** takes a few MiB, its own copy of the [shared bytes](api.md#shared-bytes) and [prepared
  states](api.md#prepared-environment) it has used, source texts with their compiled forms, what programs left behind,
  up to 256 MiB before isotape replaces the process, and for [about half a minute](#what-stays-when-a-program-has-ended)
  the heaps of programs that have ended there: up to about 1 GiB with the default limits, if 8 programs of a tenant ran
  at once and each filled its heap, and up to 4 GiB with `'shared-process'`. With `keepReady: 'everything'` also a
  [loaded environment](api.md#processes-and-keepready), up to 360 MiB and its `ArrayBuffer`s. Take as many places as you
  have tenants that are active within `idleProcessMs`, if that fits into your memory.
- **More places than `maxRuns` do not let more programs run at once.** But hostile tenants can take up to four times as
  much memory with 256 places as with 64: with programs that do not stop, see [the table for an
  attack](#how-many-processes-and-programs-can-there-be-when-somebody-attacks), and with the heaps that many of them
  leave within the same half minute.
- **Your service pays for each place as well.** It keeps the source texts of a process in its own JavaScript heap until
  that process ends. For all processes together they take at most [an eighth of that
  heap](#how-much-room-is-there-for-source-texts), 512 MiB of 4 GiB. If that is too little for the programs of all
  places, texts leave, and are sent and compiled again when they come back. That costs time, and no run is lost. With
  large programs and many places give Node a larger heap with `--max-old-space-size`.
- **Each process also takes [open files](#how-many-files-does-isotape-open) of your service.**

## What does your service hold?

**Short:** with the defaults up to 576 MiB for what programs send, up to an eighth of the heap of Node for source texts,
and what your own functions answer, which only you can bound.

At most about `maxRuns × 2 × (valueBytes + outputBytes)` for what programs send: arguments of calls in flight, results
and output. With the defaults that is 576 MiB. On top come:

- your own data on the way to programs: inputs, `code` and `modules` of each run that waits or is at work;
- up to 8 MiB of source texts for each tenant of each process, at most 64 MiB for a process, also while it is idle, and
  [an eighth of the heap of your service](#how-much-room-is-there-for-source-texts) for all processes;
- for a moment, outside of that heap, once more the source texts that a process is just being sent, also of texts that
  had to leave meanwhile;
- the answers of at most `hostCalls` calls for each run, some until the run ends, see [how much they
  take](#how-much-can-the-answers-to-one-run-take);
- what your functions keep, and an argument they attach to an error they throw, because `hostErrors` holds the error.

### How much can the answers to one run take?

**The most that answers to one run, also a hostile one, take in your service** is `hostCalls` answers of the largest
size your functions return, one more whose end the pipe has not written yet, and about an eighth of all that on top.

Those on their way to the process are at most 4 MiB and two answers: 4 MiB and one answer that the program has not taken
yet, and the one whose end the pipe has not written yet. They can take up to twice their size, and each small one can
keep a buffer of 64 KiB that it shared with other messages, so up to `hostCalls` of these. While an answer is copied, it
needs up to three times its size, one answer at a time, and what is left over from that stays until the garbage
collector of Node frees it.

A text in which one character is outside Latin-1 takes two bytes for each of its characters. How large an answer is,
only your functions decide: isotape refuses none that a message can carry. `limits.hostCalls` lowers the bound for a
run, `maxRunsPerTenant` for all runs of a tenant, `maxRuns` for the service.

On top of that comes what small messages keep of such buffers while they are written to the process: about 1 MiB at most
for each process, also if a program that broke V8 stops its process from reading. At a time there are at most as many
processes as the larger of `maxProcesses` and `maxRuns + 1`, the spare one
([Processes](api.md#processes-and-keepready)), and up to `maxProcesses` more while setups run.

A program that computes takes no answers, and isotape gives its process only the first 4 MiB and the answer that passes
them. The others wait in your service, and count as calls in flight. Up to 64 MiB of [large bytes](api.md#large-bytes)
for each run lie in a file instead, and do not wait for the program. An answer is copied as soon as your function has
returned it, or its promise is fulfilled, so it takes this memory beside what you keep yourself.

**On Linux, [large bytes](api.md#large-bytes) in the answers to one run take up to 64 MiB of a file in memory first,**
on top of these numbers and until the run ends, or for a [program that does not stop](api.md#programs-that-do-not-stop)
until its thread is back or its process has ended. They do not count toward the 4 MiB. Your service counts their calls
as in flight only until the process was sent where the bytes are; calls that wait in the program still wait until it
takes these answers. What finds no room there is an answer like any other.

[Answers of host functions](api.md#host-functions) that a program does not take lie in its process up to 4 MiB and one
answer for each run, [large bytes](api.md#large-bytes) up to 64 MiB for each run in the file, and the rest in your
service, at most those of `hostCalls` calls for each run. A tenant can bring this about with every run it has, so it has
at most `maxRunsPerTenant` times that. No limit of a program counts them, but in its process they count for [the bound
of all](api.md#a-whole-process-has-a-bound), as does anything else you send while it arrives. Each run has its own 4
MiB: one that takes nothing keeps no answer of another run waiting, also in `'shared-process'`.

### How much room is there for source texts?

**In your service,** for all processes together, with either placement. Your service keeps a copy of each text that a
process has, to recognize it when it comes again. These copies have room for an eighth of the heap that Node allows your
service, in all `Isotape` objects of a thread together. With 4 GiB of heap that is 512 MiB;
`v8.getHeapStatistics().heap_size_limit` says how much heap there is, and `node --max-old-space-size` changes it. A
character takes one byte, or two if the text has one beyond U+00FF, and each text counts 4 KiB more.

When the room is full and tenants have more than an eighth of it in all processes together, the one with the most gives
way first, with its texts not used for the longest time. So a tenant with ever new texts takes at most an eighth from
the others, and then pushes out its own. If nobody has more than an eighth, the texts not used for the longest time
leave, whoever they belong to. No run is lost by it: a text that has left is sent and compiled again. Texts of runs on
their way to a process come on top here too.

**In a process.** All tenants of a process together have room for 64 MiB of texts, eight times the part of one. When it
is full, those not used for the longest time leave, whoever they belong to, and a run whose text has left sends it
again. A tenant with ever new texts takes at most 8 MiB of that room from the others, and then pushes out its own. Texts
leave whole, so the last one that makes room may be larger than what was missing.

Texts do not count there while a run that names them is on its way to the process. They come on top, at most those of
`maxRuns` runs, and push out no other tenant's; in the 8 MiB of their own tenant they do count. isotape does not limit
how large `code` and `modules` are, nor how many modules there are, so check both before you call `run` with a program
of somebody else.

## How many processes and threads can there be?

**Short:** let the system allow more than 160 for each process with the defaults, 256 with `'shared-process'`.

The system allows a user, or a container, only so many together (`ulimit -u`, `TasksMax=` of systemd, `pids.max` of a
container, `--pids-limit` of Docker). When they are used up, no new worker process starts, and no other program of that
user either.

An honest worker process has up to 23 threads, one for each run that it may have at a time, and up to 64 more on which
programs that are over are taken down. Those for runs stay for the next ones. As a rule it is far fewer. A program that
has broken out of V8 can start more. So the [starter](api.md#life-cycle) looks at least four times a second, at moments
that a program cannot foresee, and ends a worker process with more than 128 threads and 4 for each run: more than 160
with the defaults, or 256 with `'shared-process'`. However high you set `maxRuns`, 385 are always too many, because at
most 64 runs have [room in the heap of a process](#how-are-heaps-counted). The runs in it end `'lost'`, and the reason
says how many it had.

**What stays open.** Where a worker process has [a group of its own](#a-memory-group-for-each-worker-process), nothing:
Linux gives it no more than 16 threads above that number. Elsewhere, between two looks, such a program can start as many as the system allows. A start of a process that
is refused then is tried again for one to two seconds, so as a rule it only takes longer. But if another worker process
needs a new thread in that quarter of a second, that process ends and its runs are `'lost'`, or `run` rejects
`ISOTAPE_WORKER_START_FAILED` if it was not up yet. And a program can do this again with each run you give it.

Let the system allow more than isotape can need, and that is the number of threads above which it ends a process, times
the number of processes there may be: with the defaults and `maxProcesses: 64` 160 × 65, the [spare
process](api.md#processes-and-keepready) counted, so 10,400, and with 256 places 41,120. While you call `prepare` it is
10,240 more, or 40,960. That is beside what your service needs itself.

## How many files does isotape open?

**Short:** on Linux 4 in your service for each worker process. If `ulimit -n` allows too few, new processes do not
start.

**On Linux each process takes 4 open files of your service:** about 1,030 with 256 places, and up to 1,024 more while
you call `prepare`. If `ulimit -n` allows fewer, runs that need a new process fail, mostly with
`ISOTAPE_WORKER_START_FAILED`, even while others are idle ([#341](https://github.com/rifty-labs/isotape/issues/341)).

**On macOS,** too, only the process fails to start for whose pipes your service has no room. isotape has to try that
ahead here, with 11 files, because Node would close its connection to the starter otherwise. If other code of yours
takes the last files in the milliseconds after that, Node does close it, and all worker processes of that `Isotape` end:
their runs end as [when the starter ends](api.md#life-cycle), and the reason names the limit. There is no bound here for
the files of a worker process but that of your service. With Node's `--permission`, let your service read `/dev/null`:
isotape tries with that file, and no worker process starts without.

## How are heaps counted?

**Short:** all heaps of a process share 4 GiB, and the runs in it take at most 3584 MiB of them. Large strings and
arrays take more of that than they have bytes.

In one process all heaps together have 4 GiB on platforms where V8 packs its pointers (at first linux-x64 and macOS).
3.5 of them are for programs: 20 runs at once with the default `heapMiB` of 128. In the default placement runs of a
tenant that no longer fit into its process wait. This does not bound what a tenant holds: beside a program that takes
more than counts, each next run can [get a process of its
own](neighbours.md#for-room-in-the-heaps-because-of-a-program-that-goes-on). So plan with `maxRunsPerTenant` × `heapMiB`
for each tenant.

The runs in a process take at most 3584 MiB of its heap together. Each counts with its `heapMiB`, 48 more, and what its
[prepared environment](api.md#prepared-environment) wastes, mostly next to nothing: so there is room for 20 runs with
the default `heapMiB`.

In `'shared-process'` all programs together hold no more memory than [can be in the default
placement](#how-many-processes-and-programs-can-there-be-when-somebody-attacks), with the default options. With
`maxProcesses: 1` they can hold more than there. Each further process adds itself, and its own copy of texts, prepared
states and shared bytes. But one tenant can hold more at a time. In the default placement its runs share one process and
its 3584 MiB, so of 8 with `heapMiB: 2048` one is at work, unless a further program of that tenant takes more than
counts: then those that [find no room](neighbours.md#for-room-in-the-heaps-because-of-a-program-that-goes-on) get a
process each. In `'shared-process'` each gets one anyway, and all 8 are. If that is too much, a smaller
`maxRunsPerTenant`, `heapMiB` or `maxProcesses` makes it less.

The 4 GiB are given out in steps of 256 KiB, and a string or an array of more than 128 KiB has steps to itself: 130 KiB
take 256, and 260 take 512. An array that you make shorter keeps its last step, so 5000 arrays of one number each take
about 1.2 GiB if they were long before; `slice` makes one that does not. V8 does not tell isotape which of its pages
hold large objects. So a program with hundreds of them beside many small objects may count with up to twice what it
takes, and can end with `'memory'` below its `heapMiB` if there is not enough left for it, as told next.

The `heapMiB` of a program and 48 MiB more of these addresses are its part. **It can have more as long as no other
program needs it,** and as long as about 290 MiB are free in one place: a stopped program may need up to 256. If it asks
for a large object, there has to be room for that in the same place, too. Arrays that were made shorter can use up the
places long before the 4 GiB are full, because what they gave back lies between them. A program that needs still more
then ends with `'memory'`. If it is inside one long step of V8 at that moment, it may not hear that in time, and [its
process ends with it](#why-did-a-run-end-with-lost). Within its part a program is not stopped for that. What the other
programs have can lie so that there is no such place, also if each of them keeps to its part.

Before a program with more than its part is stopped, V8 collects all of its garbage, for one program of the process
after another. In `'shared-process'` it can wait there for the programs of [other
tenants](neighbours.md#by-large-strings-and-arrays-in-shared-process). One that keeps to its part does not wait there. It
is not stopped because others need these addresses, but in [rare cases](#others-had-a-part-in-it) it finds no place
among them.

A program that is stopped can get a little more, a tenth of its part and at most 16 MiB, if that much is free, and one
at a time up to 256 MiB. If that is not enough, its process may have to end with it: see [A full heap beside
others](#why-did-a-run-end-with-lost).

## When does what a program has dropped go?

**Short:** V8 looks through the whole heap only when it is nearly full. Above 64 MiB for one tenant in a process isotape
asks for it earlier.

isotape asks V8 to look through the whole heap when the programs of one tenant hold more than 64 MiB together in a
process, heaps and buffers: first the program that can have the most garbage. The program stands still meanwhile, and
that counts for its `cpuMs` and `wallMs`.

It is asked only if it holds at least 16 MiB more than was left the last time, and at least twice what was left then; if
isotape has seen it hold less since, that counts as what was left. Before the first time, what the program began with
counts so, its `input` too. So a program that drops nothing is asked each time it has doubled, and one that no longer
grows is not asked again. isotape looks each time a program has grown by 8 MiB.

It is reached between two steps, also in a loop without `await`, and while it waits for your service. One long call of
V8's own, such as `indexOf` on a huge array, takes no notice until it is over; after a second the tenant's next program
is asked. A program with more than 128 MiB on its heap is not asked, since that would take V8 longer. What it has
dropped stays until its heap or its `buffersMiB` is nearly full. One that would otherwise have to end for its
[objects of `Temporal`](#what-do-objects-of-temporal-take) is asked all the same.

What other tenants hold in heaps and buffers does not matter, also in `'shared-process'`: many tenants there with less
than 64 MiB each are not asked, however much that is together, and only their own limits bound it. All this is about
heaps and buffers. For the machine code of JavaScript there is [a rule of its own](#who-gets-the-room-for-machine-code):
when the room for that gets short, a program with more than its part of it is asked too, whether it grows or not, and in
`'shared-process'` also for what other tenants have.

**While V8 looks through the whole heap, a program does not hear that it has to stop.** Mostly that is a matter of
milliseconds, but it goes by what is on the heap, and not only by how much: in rare cases it takes a second and more,
also with less than 128 MiB. Once that took longer than 200 ms, isotape does not ask this program again. So a stop can come
late like that once in a run for what isotape asks, and else only when V8 looks of its own accord because a limit is
near. The exception are programs with very many [objects of `Temporal`](#what-do-objects-of-temporal-take) and others
like them: they are asked again, because they would have to end otherwise. In `'shared-process'` a program
that has not stopped after a second [costs all tenants in the process their
process](neighbours.md#by-a-program-that-does-not-stop).

## How are buffers counted?

- **A resizable buffer counts in whole pages** toward `buffersMiB`, 4 KiB on most machines and 64 KiB in a WebAssembly
  memory, however few bytes it has. If it shrinks, it still counts for the most it has held, until the program lets go
  of it.
- **`buffersMiB` counts buffers that are in use, not the gaps that freed ones leave.** A program that frees most of its
  buffers but keeps a few of each size keeps the memory between them too, until it ends. Only the system knows of that
  memory, so isotape asks it how much the whole process has, a few times a second while programs run, and twenty to a
  hundred times near its [bound](api.md#a-whole-process-has-a-bound) and for a while after it was near or past it.
- **A buffer of exactly 4096 or 8192 bytes takes a third more than that in memory.** Some bytes come on top of each, so
  only three fit where four would. `buffersMiB` does not count that, but [the whole
  process](api.md#a-whole-process-has-a-bound) does: it has 512 MiB for this and all else that no limit knows. If a
  program keeps very many of them, take one large buffer and cut it into parts.
- **There are limits for the addresses they take, too.** An honest program rarely reaches
  them. Buffers of up to 960 KiB, 8 bytes less to be exact, lie among V8's own blocks. When those and the buffers have
  taken 8 GiB of addresses in a process, each program there gets an equal part of the next 4 GiB, and then no new buffer
  of that size. What buffers have taken stays taken, also when they are gone. Larger ones have addresses of their own
  and give them back. A program can have 1,024 of them at a time. If others run in the same process, it can have up to an
  equal part of that, less if others have more, and 64 in any case. For one more it gets the same `RangeError`. The
  buffers of a prepared environment count too, and it [may leave](api.md#prepared-environment) only as many as each run
  has room for. What that means [for neighbours](neighbours.md#by-the-addresses-for-buffers). Resizable buffers and
  WebAssembly memories do not count here.

**Why there is no limit for the addresses of all else.** On Linux and macOS a process has 128 TiB of them. The 64
programs that V8 has room for can reserve 1 TiB each, and that is half. What can run
out first is [the number of mappings](#how-many-mappings-can-a-process-have).

## How many mappings can a process have?

**Short:** if you use `'shared-process'` on Linux, set `vm.max_map_count` to 1048576, or leave it if it is more. With less, hostile programs of one
tenant can end the process, and the runs of all others in it are lost.

A mapping is a piece of the addresses of a process that the system keeps apart from the rest. V8 needs more of them as programs take
memory in many pieces. Linux allows each process only so many, often 65,530, on some newer systems 1,048,576. If it refuses
V8 one, V8 usually ends the process, and its runs are `'lost'`. isotape does not count them, and ends nobody before that happens. In the default placement a tenant
can only end its own runs like this.

```sh
sysctl vm.max_map_count                                                      # how many there are
sudo sysctl -w vm.max_map_count=1048576                                      # until the next restart
echo 'vm.max_map_count=1048576' | sudo tee /etc/sysctl.d/90-isotape.conf     # and after it
```

It is one number for the whole machine, so if your service is in a container, do this on the machine around it. With `'shared-process'` and
fewer than that, your service hears the warning `ISOTAPE_FEW_MAPPINGS` once (`process.on('warning')`, by default on its error
output), also if isotape cannot read the number. `--disable-warning=ISOTAPE_FEW_MAPPINGS` keeps it off that.

In [gVisor](api.md#inside-gvisor) the number says nothing: it is always very high there, and the limit of the machine around the container may
hold all the same. So set it on that machine.

**How near do programs come?** What hostile programs reached in our tests, 19 of them at once in one process, which is nearly
as many as [fit](api.md#placement) with the default `heapMiB`:

| Limits | Mappings |
|---|---|
| the default ones | 42,343 |
| `cpuMs` and `wallMs` 100,000, the others as by default | 66,132 |

So with 65,530 it takes more processor time than the default, as far as we have seen. In the second row the system allowed more, and nothing
ended. 63 programs with a `heapMiB` of 8 had fewer. An older test with 20 programs and the default `heapMiB` came to 53,931, and we
did not write down its time limits. We never came to 262,144.

**Where 1,048,576 comes from.** It is a calculation: the most that 64 programs can have, as many as V8 has room for in a process.

| What | How it is counted | Mappings at most |
|---|---|---|
| V8's tables of functions, if nearly all of the functions are gone and V8 has not cleared up yet | 512 MiB for each program, in segments of 64 KiB | 524,288 |
| V8's tables of what else its objects need outside the heap | 2 for each 64 KiB of the heaps | 131,072 |
| `malloc` | 16 GiB in pieces of 2 MiB, 6 each | 49,152 |
| the heaps | 4 GiB in steps of 256 KiB, 3 each | 49,152 |
| the C++ halves of objects | 3 GiB in pages of 128 KiB, 2 each | 49,152 |
| WebAssembly modules | 256 for each program, 3 each | 49,152 |
| WebAssembly memories and resizable buffers | 128 for each program, 3 each | 24,576 |
| larger buffers | 5,056 for all, 3 each | 15,168 |
| machine code of JavaScript | 512 MiB in steps of 256 KiB, 3 each | 6,144 |
| the table of WebAssembly functions | 128 MiB in segments of 64 KiB | 2,048 |
| threads, libraries and the rest | an estimate from what we measured | 2,048 |
| together | | 901,952 |

It is no guarantee. Into how many mappings a piece of a heap falls is measured, not enforced, and the last number is an estimate.
[Shared bytes](api.md#shared-bytes) come on top, one mapping for each of them in each run that has them. On macOS there is no such setting,
and we have not looked for a limit there.

## What is working memory?

**Short:** what V8 needs outside the heap to do its work. A program that holds more than 256 MiB of it ends with
`'memory'`, and all of a process together may hold 2 GiB, without [some
pages](#what-do-objects-of-temporal-take).

**V8 needs working memory outside the heap** to parse and compile, for regular expressions, for `Intl`, `Temporal`,
`normalize`, `JSON.parse` and `JSON.stringify`. isotape counts it for each program, and the bounds are fixed: a program that holds
more than 256 MiB of it ends with `'memory'`, whatever its `heapMiB`. Real code stays far below: running the 9 MB
TypeScript compiler takes 20 to 30 MiB.

**The programs in one process share a bound too**, 2 GiB of working memory without [some
pages](#what-do-objects-of-temporal-take), and what ended programs have [left
behind](#what-stays-when-a-program-has-ended) is part of it. What a program still holds after it was told to stop is
not. Past the bound, programs end with `'process-memory'` until the others fit: those of the tenant who has the most at
that moment, the largest first, whoever took the last of it. What its ended programs left counts for a tenant. One that
has no more than an equal part of the 2 GiB, shared by all tenants that hold or have left some of it, loses no program
for this, unless there are more than 3 GiB. For [the whole process](api.md#a-whole-process-has-a-bound) that promise
does not hold. In the default placement all programs of a process are one tenant's. In rare cases a program can also end
because of others through the [heaps](#others-had-a-part-in-it) of a process, with `'memory'`.

**A small block counts with all that it takes.** V8 asks for this memory in blocks, and its allocator keeps some bytes of
its own in each and rounds up to 16. So on average a block of 100 bytes counts as 112, and one of a single byte as 16. That matters
only for a program that makes V8 take millions of them.

### What do objects of `Temporal` take?

**Short:** a program can keep about 1.5 million of the smallest at a time, and those that it drops do not end it.

V8 keeps a part of each object of `Temporal` outside the heap, and that counts as working memory: some 175 bytes for a
`Temporal.PlainTime`, and 250 for a `Temporal.Duration`. So 256 MiB are enough for about 1.5 million of the first or 1
million of the second, if the `heapMiB` has room for the rest of them, some 30 bytes each. A program that needs more can
keep numbers or texts, and make the objects when it works with them.

- **A good part of it is in pages of 128 KiB,** and V8 cannot give one back while a single object in it is still in use.
  Each page counts in full. So a program that made very many and has kept a few of each thousand still holds much.
- **What a program drops is no reason to end it.** V8 frees nothing in these pages before it collects all garbage, and
  is in no hurry to do so. So when a program is past 256 MiB with them, isotape first asks V8 to collect, and ends the
  program only if it is still past that afterwards. A program that lives close to the bound and drops many collects often,
  which costs processor time.
- **So the bound is less sharp here.** A program that has grown by less than a sixteenth since the last collection is not
  asked again, so it can hold 16 MiB more than 256. If collecting takes it more than 200 ms, or it has more than 128 MiB
  on its heap, that is half instead of a sixteenth, so 128 MiB more. And in one long call of V8's own nobody can ask it:
  there it is lost past 512 MiB, like one that takes any other working memory.
- **It does not hear that it has to stop while it collects,** and on a busy machine many such programs at once make that
  long. In `'shared-process'` this can [cost all tenants in the process their
  process](neighbours.md#by-a-program-that-does-not-stop). Close to the bound each new module of WebAssembly can have it
  collect, too.
- **For the 2 and 3 GiB of all programs together these pages do not count,** only the rest of such objects does. What [the whole
  process](api.md#a-whole-process-has-a-bound) may have includes them, as it includes all memory.

The C++ halves of some other objects are in these pages too, such as those of `Intl.PluralRules`, `Intl.DisplayNames`,
`Intl.Segmenter`, `Intl.v8BreakIterator`, and of modules and memories of WebAssembly. So is what V8 needs to call a function
of WebAssembly with more than ten parameters. They count in the same way.

### What else counts, and what does not?

Starting from the state of an `environment` takes working memory that is not counted, because your own setup decides how
much, and no program: see [what it takes](#what-does-a-prepared-environment-take). What a program makes V8 take once it
runs is counted as without an `environment`. For [the whole process](api.md#a-whole-process-has-a-bound) it counts like
all that the system sees. It has room in the line for working memory, unless the state is large, consists of very many
small things and many runs begin from it at once: loading it can take 5.3 times its size for each.

What V8 works out for `Intl`, such as tables of dates for a calendar, stays in the process after the program that asked
for it has ended. So does some of what it needs for WebAssembly. When programs have left more than 256 MiB, isotape
replaces the process; for the runs in it see [Can a tenant wear out
processes?](neighbours.md#can-a-tenant-wear-out-processes) Those may leave more before they end. It counts toward the 2
GiB of all, past which programs are stopped.

V8 also holds memory that isotape cannot count, such as its own tables. One is for the [functions of WebAssembly
modules](api.md#webassembly), with 8 bytes for each: at most 10.5 MiB for one program with all its imports, and
isotape sees to it that never all of its 128 MiB are open. For [the whole
process](api.md#a-whole-process-has-a-bound) it counts all the same, and has 512 MiB there with all else. The largest that
one program can fill is that of its JavaScript functions, with 32 bytes for each on x64 and 16 on arm64. Three million functions took 94 MiB there on
x64, beside some 440 MiB of the heap. So a program can have about a fifth more than `heapMiB` in that way. It is gone when
the program is.

## Who gets the room for machine code?

**Short:** each program has a part that nobody can take from it, though in rare cases one within its part [ends
too](#others-had-a-part-in-it). One with more than its part can be ended when the room gets short, in `'shared-process'`
also because of another tenant's.

**The programs in one process also share the room for machine code**, that of functions which run often and of regular
expressions: 512 MiB on x64, 256 MiB on arm64. It counts toward `heapMiB` too, but V8 gives each piece of more than 128
KiB whole steps of 256 KiB, so this room can be used up sooner. When only an eighth of it is free, a program that has
more than its own part is asked to collect its garbage, which takes some of its `cpuMs`, and if that is not enough it
ends with `'process-memory'`. In [the bound of the whole process](api.md#a-whole-process-has-a-bound) this room is a
line of its own. Few programs come near: it takes some hundred functions or expressions that are hundreds of times
longer than usual ones, or a few expressions that are much larger still.

**The part of a program.** Each program has its own part of this room, and nobody can take that from it: its `heapMiB`
plus 48, divided by 8 on x64 and by 16 on arm64, in whole quarters of a MiB. With the default `heapMiB` of 128 that is
22 MiB, or 11 on arm64. It gets more while there is room.

**Who makes way when the room gets short.** Those with more than their part make way, one after the other: first the
tenant whose programs have the most beyond their parts together, and of those the program with the most. (If another one
has nearly as much and they open more at that very moment, it can be that one.) So a program within its part is never
ended for the others, but for the gaps named below. One with more can be ended because of another tenant in
`'shared-process'`, though not before that tenant's own programs as long as they have more beyond their parts together.
Before that it is asked to collect its garbage, at its own cost.

**Who ends without having collected.** One that does not hear that for a quarter of a second, since it is in one long
call of V8, is passed over, and ended if the others have none, or as soon as a program that waits for room has only a
quarter of a second left for it: then those that were asked have 50 milliseconds, or less if it has less. And a tenant
can bring that about again and again: each time the room gets short after 80 MiB of it were free, or 40 on arm64. Until
so much was free nobody is asked twice. So a program that has collected can be ended when the room gets short again,
whatever garbage it has by then.

Two more kinds of programs end without being asked: one with more than 128 MiB on its heap, or that once took more than
200 milliseconds to collect all of its garbage, since it would hear only afterwards if it had to stop meanwhile. There
the others with more than their part are asked first. And any program, if the room fills faster than it can collect.

**What stopped and ended programs keep.** A program that does not stop when told keeps its code, until its process ends
if it never stops, and after 50 milliseconds, or 10 if there is hardly any room left, others with more than their part
have to go in its place. The same holds for one that has ended, until its heap is gone: with a million small buffers on
it that can take a second. What such programs keep counts for their tenant: its others go first.

**The gaps.** If what such a program keeps and the parts of the others do not fit together, or if what is free is in
pieces too small for a long function, a program can end with `'memory'` within its part, and its process ends as after
any program that cannot be stopped. The same can happen to a program that finds no room when its own heap is full or
nearly full: it is told to stop and does not wait. A heap is full here when all of it is taken but [the part for new
objects](#the-programs-own-doing), and large strings and arrays count with the whole of their memory pages. And it can
happen if a program compiles a regular expression with many MiB of machine code, or several do at the same moment: one
can need more than 80 MiB in one piece, and V8 does not hear while it compiles one.

**How long a program waits for room.** Each time that a program finds no room, now and then also for something else on
its heap, it waits up to half a second for those that were told to stop or have just ended, or for one that takes its
room first, also for another tenant's. As soon as more than half of the room is taken it also waits if there is enough
in all, while somebody has just ended or was told to stop for this room: what is free can be in pieces too small, and
this may be its last try. It does that for 50 milliseconds from the first time that there was enough, however often
other tenants' programs end or fill the room again. Then it takes the next room there is, unless another program has its
turn to take some: it waits for that one too, within the same half second. V8 can try a few times for one piece. If the
program has lost its turn between two of these tries, mostly because the room was filled again, the 50 milliseconds
begin anew within that half second. The room that it lets pass can be the last: if others fill all of it right after
that and do not stop when told, the program can end as under "The gaps", though it had found room. Without this wait
that would happen more often: a program would go on with a piece too small, a moment before a large one is free.

Once it is told to stop, it gets no new half second for the next piece, only what it has not yet waited. That counts for
its own `wallMs`. One that has compiled a WebAssembly module, or only checked one, can also wait so for faster code of
its JavaScript, each time that V8 tries to make some, though it could do without.

And on macOS isotape cannot always see that code is gone. A program that had far more than its part before can count
with up to twice what it has left, and be ended for that.

## What are the small blocks that threads keep?

**Short:** memory that a program has freed and that its thread keeps for the next one. A line of the
[table](api.md#memory-to-plan-for) has room for them.

They are kept so that programs that need many do not wait for each other: up to 224 KiB on the thread of each run, on a
Mac 66. No limit of a program counts them, and the bound of the process has [room for them](api.md#memory-to-plan-for),
with the memory around them, for as many threads as there are runs. By default they stay there for the next run of the
same tenant. They go after a second without one, or before the thread makes an [isolate ahead](api.md#what-a-run-costs).
In `'shared-process'` they go right after each run, before another can use the thread. A hostile program can have each
of them keep the memory around it as well. Calculated, that is at most 31 MiB for each run. A Mac keeps fewer blocks
because its memory pages are larger.

For the 8 runs that a tenant has at once by default, that is 250 MiB. It can be more, because it counts for each thread:
you have the result of a run before it is cleaned up, and the next ones can begin on other threads then, several of them
if a large heap takes long to clean up. A tenant can keep that up for as long as it goes on. What bounds it is the room
for heaps in a process, about 20 at the default `heapMiB`: 620 MiB. In `'shared-process'` that is the most for all
tenants together, because a thread has given its blocks back before the next run waits on it. In the default placement
the runs that wait for that room come on top, up to 8 for the one tenant of the process: 870 MiB. It is more with a
smaller `heapMiB` or a higher `maxRunsPerTenant`. What a program that [does not stop](api.md#programs-that-do-not-stop)
keeps goes with its process.

V8's own threads free buffers for all programs of a process, and keep small blocks too. There are as many as the machine
has processors, 16 at most. All of them together keep at most 109 MiB, on a Mac with an Apple chip 116, until the
process ends, also after the program is over. By default a tenant can bring that about only in its own processes, in
`'shared-process'` one tenant can do it for all. The few threads of isotape itself have the same bound, about 7 MiB
each.

## What stays when a program has ended?

**Short:** its heap for about half a minute, and a little of what V8 made for it for as long as the process lives. When
that is more than 256 MiB, isotape replaces the process.

**The heaps of programs that have ended stay in their process for about half a minute.** The next programs there begin
sooner with that memory, whoever's they are. It is at most 4 GiB for a process, together with the heaps of programs that
still run. In `'shared-process'` one tenant can leave that much beside the runs of all others. What no program has taken
by then goes back to the system, except for 16 MiB at most. isotape does not take it away itself: every 15 seconds it
asks V8 to, and V8 does it beside the runs. So no run waits while it goes back, no tenant can put it off by starting
runs or making garbage, and half a minute is no guarantee. In 30 processes that did nothing more after a burst of runs,
all of it was gone after 3 to 18 seconds; measured on linux-x64.

Asking takes 8 MiB of the 4 GiB for a moment. If just these are missing for a run that begins, whoever's it is, that run
waits for this moment, at most once in 15 seconds. If the programs at work may still take all that is left of the 4 GiB
but these 8 MiB, isotape does not ask, and tries again 15 seconds later. That can go on for as long as those programs
run, see `wallMs` in [Limits](api.md#limits). If a new run needs the room, it goes back at once.

Some of what V8 makes for programs stays in the process when they are gone, see [WebAssembly](api.md#webassembly). When
it is too much, the process gets no more runs, and those in it have all the time of their limits. It holds nobody's
place, so nobody's run is ended for it. A run that was on its way to it begins there, or goes back to the queue. What
that means for the neighbours: [Can a tenant wear out processes?](neighbours.md#can-a-tenant-wear-out-processes)

## When is the place of a run free again?

**Short:** for most runs as soon as you have the result. If the program held 16 MiB or more, its tenant gets the place
back when that memory is free.

You get the result of a run before V8 has given back what the program held. For most programs that takes 0.1 to 0.2 ms
more, and nobody waits for it. A program that holds much takes longer: some 1 ms for each MiB of [working
memory](#what-is-working-memory), which is what many small buffers take, and far less for large buffers and for the
heap. The worst that we have found took about half a second, with `heapMiB` and `buffersMiB` at 1024: with higher
limits a program can hold more. These times were measured on a busy machine, so take them as hints.

**So a run whose program holds 16 MiB or more at its end keeps its place in `maxRunsPerTenant` until its memory is
free.** Heap, buffers and working memory count together, garbage included, and so does what the run got from its
[prepared environment](api.md#prepared-environment): with a large one that is every run. [Shared
bytes](api.md#shared-bytes) do not count. Else a tenant could have two programs in memory for each place that it has.
What that means for you:

- The result does not come later.
- If the tenant has no other place, its next run waits for that. The time is in its `usage.waitedMs`.
- It takes no place in `maxRuns`, so other tenants do not wait for it. If one of them needs the process and nothing else
  runs there, isotape ends that process and starts a new one, and the memory is free at once. Then the next run of the
  first tenant needs a new process too.
- A run with less costs nothing more. Below 16 MiB the memory is free after some milliseconds, whatever the program
  made.
- That goes also for a run with less that has written to large shared bytes: the system takes its copies back faster than
  the next run can write its own. With 1 to 4 GiB written in each run we saw at most some 25 MiB more than the runs may
  have, for each place and for some milliseconds.

If the memory is not free within a minute, isotape ends the process. No program can bring that about, as long as it has
not broken out of V8.

### What can a tenant use beyond `cpuMs`?

`cpuMs` counts the thread of a program. V8 collects garbage on more threads, up to 16 for all programs of a process and
no more than the machine has processors, and what they do is on nobody's `cpuMs`. Nor is giving back the memory after
the end. Programs that make many small buffers use these threads most: with 350,000 buffers of 256 bytes in each run, a
tenant with one run at a time kept about 2 processors busy, and took some 3 times the `cpuMs` of its runs. That was on
one busy machine, so take it as a hint and not as a bound. isotape does not bound this time. Fewer runs of a tenant at
once make it less (`maxRunsPerTenant`), and [a limit around your service](api.md#a-limit-around-your-service) bounds it
for all together.

## How does isotape hold the bound of a process?

**Short:** it asks the system how much the process has, whatever it is. If that is more than [the sum for its
runs](api.md#memory-to-plan-for) for two looks in a row, programs end with `'process-memory'`: in the default placement
one after the other, in `'shared-process'` all.

With the defaults that is 2.0 GiB for one run, 6.9 for 8 and 11.0 for 20. Which programs end depends on whose they are,
because nobody can say whose a gap is: one program takes and lets go, another keeps a block between, and neither may
know.

- **In the default placement** all are of one tenant. They end one after the other until it fits, first the one whose
  buffers have given back the most bytes since it began. If eight had to end and it is too much once more before all of
  [the time for waiting](#how-long-does-it-wait-for-programs-that-are-ending) is back, or if there is only one, all end,
  and the next run gets a new process.
- **In `'shared-process'` nobody is chosen: all runs of the process end,** and for a while each tenant that ever had a
  run in it has [processes of its own](neighbours.md#by-the-memory-of-the-process). Before it comes to that, when less
  than 256 MiB are free up to the bound, the process takes no more runs. Those inside go on with all their limits, and
  the next run gets a new process.
- **So a hostile tenant can end the runs of all others in its process once,** and under new names again and again. A run
  that has its process to itself, like all runs of a tenant in the default placement, never ends for this because of
  another tenant. Use the default placement where that matters. It can still be `'lost'` by [the memory of the
  machine](neighbours.md#by-the-memory-of-the-machine) or [by threads](neighbours.md#by-threads).

### How long does it wait for programs that are ending?

While a program is on its way out, for whatever reason, and still has its memory, isotape waits before it ends others or
replaces the process, but no longer than 12 seconds, and not if the process gets 256 MiB more meanwhile. The same goes
for the heap of a program that has just ended, until V8 has given it back. After that two looks have to find too much,
up to 50 ms apart, and no program knows when they come, except that one can come when a program begins in a process that
had none.

The 12 seconds are for all such programs together, and come back only while the process is within its bound when isotape
looks, or has had no program for some 0.3 seconds or longer, four times as slowly as they went. In `'shared-process'`
the seconds near the bound count too, until the process says that it takes no more runs: then they come back at once,
and only those past the bound are gone. In the default placement each program that had to end for the bound adds 1.5
seconds and may bring another 256 MiB, because it is on its way out then too. But once 512 MiB have come on top in all,
all end. If a program does not hear that it was told to stop, the others go on for the seconds that [the process has
left](#how-far-can-a-process-be-above-it), but not past those 12.

### How far can a process be above it?

**A tenant can keep a process above [its bound](api.md#a-whole-process-has-a-bound) for some seconds, by 512 MiB, in
`'shared-process'` by 256, and what its programs take in less than half a second.** That is on top of the bound for the
most runs it had meanwhile: when some of them end, the bound falls, and what they leave can be there a little longer.
More than the sum under [Memory to plan for](api.md#memory-to-plan-for) and this it is never, except in the case at the
end of this section: for what ended programs can leave in the process we know no bound.

What programs take in that half second can be more than the 512 MiB. In our test on Linux one program alone, with the
default `heapMiB` and `buffersMiB` but 30 seconds of `cpuMs`, first left gaps between small buffers until its process
had 1.9 GiB, and then copied large arrays in a single call. The process reached 2.8 GiB, and was above its 2.0 for a
tenth of a second.

While one of its programs is on its way out, isotape waits before it ends others for the memory of the process. If that
one does not hear that it has to stop, it lasts until the process ends, about 10 seconds, and with programs that end one
after the other 12 seconds. The 12 hold also if the one that should stop stands still for an isolate made ahead
meanwhile, which can take 5. Then others go too: in `'shared-process'` all, and in the default placement one, and one
more every 1.5 seconds for as long as that goes on, and after eight all. So there it is 24 seconds at most without a
break. In a break within the bound, or without a program for some 0.3 seconds or longer, the seconds come back four
times as slowly as they went. So with breaks it can be more, and whoever stays within the bound for four fifths of the
time can be past it for the rest, for as long as it likes.

**All this is for one process, and a tenant can have several, one after the other or at the same time.** A process that
takes no more runs goes on with those it has, and the tenant's next run goes elsewhere. Each new process starts with 12
seconds of its own. So a tenant can have one process after the other above its bound. isotape does not add up what the
processes of a tenant take. What holds them together is [a limit around your
service](api.md#a-limit-around-your-service). It counts your service and the processes of all tenants as one, and does
not know whose they are.

**One case has no such bound: a process that has no program at all again and again.** isotape does not look at the
memory of a process while no program runs there. If that time is short, it counts as what the next look finds. After
some 0.3 seconds or longer, what isotape found before does not count for the next program, because that one is not to
pay for others.

So a tenant can start programs that each end within a few hundredths of a second, before a second look, and start the
next one only after such a longer break. Then nobody has to stop, and the process is not replaced for its memory as a
whole, also if it is past its bound all the time because of what ended programs have left in it. The tenant can do so
again with new programs, in its own process.

### Can an honest program end for what others left?

**Short:** yes, in two cases. In the default placement a tenant can bring them only upon itself.

- **If its neighbours leave very many tiny buffers behind.** The bound falls with each run that ends. But blocks of all
  programs lie in the same pages of memory, so the last one keeps the pages of the others if it has a block in each. We
  measured it with 125 MiB for each program: with buffers of 1000 bytes, or in a cache that kept one entry in ten, the
  last of 20 runs held less than its 2.0 GiB. With buffers of 250 bytes it held 4.4 GiB, and the last of 8 runs 1.9.
  What helps: `'process-per-tenant'`, where a tenant can bring that only upon itself, fewer runs in a process (`maxRuns`
  or `maxRunsPerTenant`), or in the program one large buffer that it cuts into parts.
- **If its neighbours have left much in V8.** What programs [leave there](#what-stays-when-a-program-has-ended) stays
  when they are gone, but the bound falls to that of the runs that go on. In `'shared-process'` isotape sends a process
  with more than 256 MiB of that no more runs, but those inside can leave more before they end. So an honest one
  near its own bounds can end. The same helps against it, and a smaller `cpuMs`.

## What does an isolate made ahead take?

**Short:** without an environment 1 to 3 MB for each process, with one what the environment takes, at most 64 MiB with
`keepReady: 'auto'`, and working memory of V8 on top, mostly little. In what follows `'auto'` is meant, unless
`'everything'` is named.

Without an environment we measured 1 to 3 MB. With one it is what the environment takes in memory, at most 64 MiB, and
working memory of V8 on top. Mostly that is little. While the environment is being loaded it [can be more for a
moment](#what-does-a-prepared-environment-take). These are hints from one machine.

An isolate with an environment that no run comes for goes 15 to 30 seconds after it was made, and V8 may keep some of
its memory a little longer. One without an environment can stay. A lower `maxProcesses` lowers the total.

### When is one made?

- **Before the first run** the [spare process](api.md#processes-and-keepready) makes one as it starts, for a run without
  an environment and with the default `heapMiB` and `buffersMiB`. Any run like that finds it, until the first run in the
  process is over, or if several go on at once, the first of them to end. Then it goes if nobody took it, unless the last
  two runs without an environment were like that. It goes sooner if two runs come one after the other that are the same
  and of another kind. It took 1.4 MiB as we measured, in that one process. A tenant whose first run is of another kind
  has that much more in its process while it goes on, not in the limits of the run. If the spare process [loads an
  environment](#how-does-an-environment-stay-loaded), that takes its place. A service with a `heapMiB` or `buffersMiB` of
  its own, or whose runs all start from an environment, cannot use this isolate and has the 1.4 MiB all the same.
- **Later** it is made when a run has ended and its result is on its way, if the last two of its kind, with an environment or
  without, had the same `heapMiB` and `buffersMiB`, and the same environment if they have one. Runs for which none is
  made at all do not count: those from an environment that is [too large for it](#and-with-an-environment), or with
  limits too small for theirs. Two calls of `prepare` make two environments, also from the same code. It serves one run
  that is like these two. So runs that always change get none.
- If runs of both kinds come to a process in turns, one of the two kinds finds its isolate.
- It is not made after a program that was stopped, and not if the heaps of the process are nearly full or have no piece
  of 1 GiB free. All heaps of a process share 4 GiB. If that is so later, the isolate goes. While a program
  that has come to its `heapMiB` has [its turn to go past its part](#why-did-a-run-end-with-lost), or waits for
  it, none is made whose environment takes more than 16 MiB of the heaps, and one that is there goes. A smaller one stays, and so does one without an
  environment.
- It is not made while the programs at work in the process need all processors it may use, the next run counted too.
  Those that wait for a host function or a timer need none. If no other program is at work there, one is made even with
  a single processor. Programs in other processes do not count there. So with a process per tenant one is made on a full
  machine too: in a test most runs were still sooner then, but the slowest ones could take longer.
- While it waits it takes a thread, and memory: without an environment we measured 1 to 3 MB. It counts for no run, and
  goes first when the heaps need the room.
- A run that finds none, or one that is still being made, makes its own and does not wait for it, unless the heaps are
  [short of room](neighbours.md#for-an-isolate-made-ahead).
- **It helps a service with gaps between its runs, not a burst.** There is one in a process, and none is made while the
  programs of that process keep the processors busy. So when many runs come to one process at once, nearly all make
  their own: 99 to 100 of 100 in a test with as many at a time as there are processors, or four times as many. When one
  comes right after the other, about half do.
- It makes the work earlier, not less. One that is made and then not used is work for nothing: at most one for each run.

### And with an environment?

It holds all of the environment. What that saves depends on what is in it: 1 to 4 ms for an environment of 1.4 MiB, 6 to
46 ms for one of 17 MiB, as isotape stores it. These are hints from one shared machine.

- An environment that takes more than 64 MiB in memory, or of which isotape stores more than 32 MiB, is not loaded
  ahead. Each run loads it, as without this isolate. What is stored can be much smaller: V8 stores a row of equal values
  as one number. With `keepReady: 'everything'` it can take up to [360 MiB](api.md#an-environment-that-stays-loaded).
- The isolate goes 15 to 30 seconds after it was made if no run has come for it. A run is also forgotten 15 to 30
  seconds after it came, if no other one from an environment follows. So one now and then causes no loading ahead. With
  `keepReady: 'everything'` nothing goes or is forgotten because of time.
- After `release()` it goes with the last run from the environment.

### What does `keepReady: 'everything'` take?

It can hold a loaded environment in each of `maxProcesses` + 1 processes at once. With one of 300 MiB that is 19 GiB for
64 places and 75 GiB for 256, on top of what the programs take. [By default](api.md#is-maxprocesses-too-small) a machine
has a place for each 256 MiB of its memory, and at least 64. So all together can take more than it has: set a smaller
`maxProcesses` then. It goes with its process, `idleProcessMs` after the last run there, so a tenant that always has
runs keeps it. A smaller `maxProcesses` or `idleProcessMs` makes it less, and so does `release()`. You can choose for a
single environment: see [`keepReady` of `prepare`](api.md#an-environment-that-stays-loaded).

## What does a prepared environment take?

**Short:** its own size in your service, in each process that has used it, and in each run. While it is loaded V8 needs
working memory on top, mostly little.

Your service holds the state, and so does each process that has used it, until you `release` it; each run then takes its
own copy inside its `heapMiB` and `buffersMiB`. V8 needs working memory for it, on top of those limits and for each run
that starts.

For a few large strings, arrays of whole numbers and `ArrayBuffer`s that is less than 1 MiB. For many small things it
goes by their number. The most we measured while a state loads was 5.3 times its size, for 4 million empty objects.

## How does an environment stay loaded?

**Short:** with `keepReady: 'everything'` each process loads it once more after two like runs in a row from it, and
keeps it until the process ends or its room is needed.

- **What it does.** In each process, two runs in a row with this environment and the same `heapMiB` and `buffersMiB`
  cause it to be loaded once more, for the next run like them. That run does not wait for the load. After it the next
  one is loaded. There is one in a process: two like runs in a row from another environment, or from none, take its
  place, also if they are another tenant's. If a process had none yet, it changes nothing before its first two runs.
- **What it does for a new tenant.** The [spare process](api.md#processes-and-keepready) loads one such environment
  before it is known which tenant comes: the one from which the last tenant that got a process began, for the same
  `heapMiB` and `buffersMiB`. If that tenant began with another kind of run, the spare process loads nothing. Nor does
  it load one that you have only prepared: a tenant has to begin from it first. The first run of the next tenant finds
  the environment loaded, and so does the run after it. If it comes earlier or has other limits, it loads the
  environment itself. With `'shared-process'` there is no spare process, and so none of this.
- **Who gets that process.** Only a tenant whose first run you call with the environment that is loaded there. What a
  process was sent can stay in its memory, where a program that breaks V8 could read it, so no tenant gets a process
  that was sent an environment none of its own runs there was called with. All other tenants wait for a start, as if
  there were no spare process. The loaded one stays for the next tenant. When two processes in a row had to be started
  because it did not fit, also if both are for one tenant, it ends, and the next one follows the last of them. So take
  `'everything'` if most new tenants start from the same environment. If they are mixed, fewer of them find a process
  ready than with `'auto'`.
- **What it costs.** All that the environment takes once it is loaded, in up to `maxProcesses` + 1 processes, until each
  of them ends: `idleProcessMs` after its last run. Take it for an environment that nearly every run needs, and not for
  each customer's own. Each spare process is sent it once and loads it once, on a processor of the machine and on no
  run's `cpuMs`, also if nobody comes for that process and [another one](neighbours.md#for-the-spare-process) stands
  ready later. The first run that finds it loaded there causes the next load at once, also if no other run follows. A
  service that has nothing left to do and did not call `close()` ends only when that is sent: mostly at once, and after
  some 30 seconds if the process hangs.
- **When it goes sooner.** With `release()`, once the runs that were called before have ended. And when the programs of
  its process need the room for their heaps, whoever's they are: it never takes that from a run. One of more than 16 MiB
  goes each time that a program [has to go past its part](#what-does-an-isolate-made-ahead-take). Or when two runs in a
  row came from another environment, or had another `heapMiB` or `buffersMiB`. So in `'shared-process'` it is there less
  often when that process is full. The next is loaded after a run that ends with room enough again. If memory that V8
  keeps of ended programs may be in the way, isotape has V8 give it back first. What all this can cost the other tenants
  of a shared process is under [For an isolate made ahead](neighbours.md#for-an-isolate-made-ahead).
- **How large it can be.** It is loaded ahead only if all runs that a process can still accept have room beside it, and
  a piece of 1 GiB stays free. As [always](#when-is-one-made), it also needs a processor that no program uses. So it can
  take 360 MiB of the memory for heaps; `ArrayBuffer`s are not in that. For a larger one `prepare` still gives the
  environment, and each run loads it. You see that by a warning with the code `ISOTAPE_NOT_KEPT_READY`
  (`process.on('warning')`, by default on your service's error output), once for each such environment. It names the
  size it has and the size that fits.

## What does `cacheDirectory` cost?

**Short:** up to 4 GiB of files, and more for a while if several `Isotape` objects write there at the same time, some
hashing at the start of your service, and a slower first start.

- **A file that is cut short, damaged, of another build, or that others could have written or read** counts as none: the
  setup runs, and its file takes the place of the old one. isotape checks a file as a whole before a worker process gets
  any of it.
- **What it takes.** `prepare` resolves when the file is written. An `Isotape` writes one at a time, so that can be
  after others. The first start is a little slower for that. Later ones read the file and hash it. If the worker's
  program file is not the very file that made the state, but a copy, as in a new container or after a new installation,
  isotape also hashes that, 50 MB, once for each `Isotape`. It does so at every start until the state is made again:
  delete the files if you want to be rid of it. The hashing runs on the thread of your service, 1 MiB at a time.
- **How large it gets.** The files take up to 4 GiB together. Before isotape writes one that would be too much, it
  deletes those that were not used for the longest time. A file is a little larger than its state, at most about 2 GiB.
  You may delete files at any time.
- **Files that are not whole yet.** Several services of the same user can share a directory. What one of them is still
  writing stays, as long as something was written to it within the last minute. After a minute without that it counts as
  left by a service that was killed, and is the first to go when room is short. If that service was only stopped for so
  long, or the clock of a network file system is a minute off, it warns as below. So the files can be over the 4 GiB for
  a while: by one file for each `Isotape` that writes at the same time, and by one for each time that a service was
  killed in the last minute while it wrote. As long as those are there, files that are whole go to make room, all if need be.
  The next file that is written after that brings them back below.
- **If the file cannot be written,** `prepare` still gives the environment, and leaves nothing of the file. isotape does
  not look at how much room there is: on a full disk nothing new is kept until you make room. Nor is anything kept where
  a network file system gives every file the mode of its mount, unless only this user has rights by it, as with 600. You
  see it by a warning with the code `ISOTAPE_ENVIRONMENT_NOT_KEPT` (`process.on('warning')`, by default on your
  service's error output), once for each `Isotape`:
  ``isotape: a prepared environment was not kept in `cacheDirectory`, so the next start prepares it again. Error: ENOSPC: …``.
  A path that cannot be a directory rejects `ISOTAPE_BAD_OPTION`.

## When is a compiled form made?

**Short:** after the second run of a text in a process, if that run ended well and has little on its heap. It takes
memory of the process, and processor time that no limit of a run counts.

The compiled form is made after the second run of a text in a process, when you have the result already. It holds the
functions that run had called; V8 compiles others when they are first called, in each run. For a program that runs once
none is made. A run that begins before the form is ready compiles too. If the second run comes right after the first, on
a busy machine or one with a single processor, the form can be made a run or a few later.

- **It is made only after a run** that ended `'ok'` and has no more than 16 MiB on its heap then, without its newest
  small objects. The prepared environment, the input and the program's own data count too. And the run may hold no more
  than 160 MiB of [working memory](#what-is-working-memory) then: V8 needs some for the form, and could not go on
  without it. Objects that the program has dropped can still be in it, such as those of
  [`Temporal`](#what-do-objects-of-temporal-take). A program that always has more is compiled in each run, as if it were
  new. Nor is a form made while the programs of the process fill more than half of the room for [machine
  code](#who-gets-the-room-for-machine-code); a later run makes it then. A form that is there is used, whatever a run has
  on its heap.
- **It is for one prepared environment**, or for none: the first that the text runs from twice in a row. Runs of the
  same text from others compile it each time, until you release that environment. If a text takes turns between two from
  the start, there may be no form.
- **What it costs:** memory of the worker process, usually up to three times the source, and at most four times and 4
  KiB. A text whose form would be larger has none. And processor time that no limit of a run counts: for usual programs
  a small part of what the run took, for a program made to be expensive more than ten times the run. Those 16 MiB bound
  it, because V8 writes only what is on the heap; and once the forms of a program and its modules have more than 16 MiB
  together, the rest is left for a later run. It is done once for each text, again only after you released the
  environment, and for one program of a tenant at a time in each process. The run that is over keeps its place in
  `maxRunsPerTenant` until its forms are made: if the tenant has no other place, its next run waits for that. A run that
  starts from forms can also have more on its heap than one that compiles: what several modules share is there once for
  each of them.

In each process one thread for a tenant makes them, one at a time, in one of its `maxRunsPerTenant` places, and as a
rule once for each text.

## What does a run cost in detail?

**Short:** one message there and one back, a new isolate, and few copies of the data.

Tests hold the steps in V8, the messages and most of the copies as exact numbers.

In V8, each run takes one isolate and one context in it, made from V8's own startup snapshot or from the prepared state,
and nothing of them is used again. It compiles the program and each module it imports, unless their [compiled
form](api.md#calling-the-same-function-many-times) is there.

| | Messages between service and worker process | Copies of the data |
|---|---|---|
| a run without host calls | one there, one back | `input` and result each: written once into the message, through the pipe, read once into the other side's objects. [Large bytes](#where-do-large-bytes-lie) in the `input`: once into a file in memory, once out of it |
| a tenant's first run of a `code` or a module in a process, or the first after it left the store | one more there, which nothing waits for | the source text once more |
| a run after which the [compiled form](api.md#calling-the-same-function-many-times) of its `code` or a module is made | one more back, which the result does not wait for; the run's place does | none |
| a run whose program holds [16 MiB or more](#when-is-the-place-of-a-run-free-again) at its end | one more back, which the result does not wait for; the run's place does | none |
| the first run of a tenant that has no process | one more there if it has a prepared environment, which nothing waits for; none if the [spare process](api.md#an-environment-that-stays-loaded) has that already, which was sent two for it | a process starts, unless one stood ready; the prepared state goes to it once |
| `prepare` | one there, one back, in a process of its own | the state: twice in that process, and once into your service; with `cacheDirectory` once more into a file |
| `prepare` that finds its file in `cacheDirectory` | none | the state: once from the file into your service, and that once for all equal calls that wait for the same read |
| each host call | one to the service, and one with the answer unless the run has ended by then; without waiting for each other: `Promise.all` overlaps them, but for [answers of 4 MiB and more together](#how-much-can-the-answers-to-one-run-take) that go through the pipe. For each 2 MiB of these at most one more to the service | its argument and its answer, as above; an answer that waits in your service may be copied there once more |
| `shareBytes` | one to each process that uses them | the bytes: once when you call it, once into each such process, where all its runs map them |
| `SharedBytes` in an input or an answer | none of its own | none; the system maps them once for the run, and copies only pages the program writes to |
| `console`, clock, randomness, timers | none | output goes back with the result |

Two short scripts of isotape's go with the context of a run. The one around `WebAssembly` runs before the program. The
one around [`JSON.parse` and `JSON.stringify`](api.md#what-a-program-finds) runs when the program first uses them, or
with an [isolate made ahead](#what-does-an-isolate-made-ahead-take). A prepared environment has the work of both in it.
V8 compiles each script once for the process: in a [spare process](api.md#processes-and-keepready) at its start, unless
it is sent an environment to load before it gets to that. There, and in any other process, it does so with the first
isolate it makes ahead for runs without a prepared environment. Until then a run without a prepared
environment compiles them itself.

On one busy machine that took about 70 µs for `WebAssembly`, and about 40 µs for `JSON` if the run uses it: a hint, no
figure. Each call of the two functions takes a few nanoseconds more than V8's own, however large the value is. A run
that makes a thousand calls or more waits 0.3 to 1 ms once, while V8 optimizes the function.

In your service, a message over 64 KiB is copied again while it is written, because its buffer grows: less than twice
its length in all; large bytes in it are not. When it arrives, one over 64 KiB, or one the pipe delivers in pieces,
costs one more copy. The longest `Uint8Array` in it, if it has 64 KiB or more, does not: your service copies it once, 64
KiB at a time, to where you get it. After about 4 ms of that, other runs have their turn. So give back large bytes in
one array rather than in several: each of the others is copied as a whole once more, and no other run is served
meanwhile. In the worker process, small calls made together are copied once more, all but the first, to go into the pipe
together, and so is a small end of the run right after them.

A worker process costs your service one order of 12 bytes to the starter when it starts, and one when it is ended. On
macOS it also opens `/dev/null` 11 times before a start and closes it again, the last three when the pipes come, see
[macOS](api.md#macos). Only the starter itself is a process your service starts: while a process starts another one,
Linux copies the tables of its memory, and your service would stand still for that, the longer the larger it is. So it
does this once and not for each worker. For the three pipes of a worker, Node reads three times and writes a short
answer to each. A run in a process that is there costs none of this.

On macOS the first worker process of an `Isotape` also waits until isotape has [tried the
sandbox](api.md#versions-of-macos). On a virtual Mac of GitHub with 3 processors and macOS 26 its first run ended about
9 ms later for that (medians of 40 starts with and 40 without: 8, 9 and 11 ms in three rounds).

## Where do large bytes lie?

**Short:** on Linux in files in memory, `/dev/shm`, at most 256 MiB for all worker processes. What finds no room there
goes through the pipe, slower and with the same result.

- **The files are in `/dev/shm`**, one for each worker process. They have no names. Of the worker processes only its own
  can read a file, and none can write to it. Nothing goes to a disk, unless the system swaps memory out.
- **Other programs that run as the same user can read and change these files** through `/proc`, as long as they are not
  in a sandbox themselves. That holds also where the system keeps them from the memory of your service. So start nothing
  you do not trust as the user of your service, or give it a container of its own.
- **The files of all worker processes together take at most 256 MiB,** at most half of `/dev/shm`, and at most an eighth
  of the memory there is: that of the machine, or the smallest memory limit your service had when it started its first
  worker process. Each process of Node counts for itself, and so does each of its threads. With `node:cluster` and eight
  processes in one container that can be all of its memory, so set `--shm-size` to what you can spare.
- **This memory counts for the container of your service,** because your service writes it. With a memory limit of 512
  MiB that is up to 64 MiB of it. It goes back to the system when the worker process has ended, not when a run has: an
  idle process keeps it.
- **Docker gives a container 64 MiB of `/dev/shm`,** so there are 32 MiB for isotape. Give it more if your inputs are
  large: `docker run --shm-size=512m`, or `shm_size` in a Compose file. In Kubernetes mount an `emptyDir` with
  `medium: Memory` there.
- **What finds no room goes through the pipe:** slower, and with the same result. So do all large bytes on macOS, where
  there is no `/dev/shm`, or if the [starter](api.md#life-cycle) may not look at your service, for example because that
  has made itself non-dumpable, or if isotape cannot tell what memory limit holds for your service: then there is a
  [warning](api.md#when-memory-runs-out) too. If your service makes itself non-dumpable later, the next worker process
  may not get its file. If a run with large bytes was meant for it, all runs that wait for that process reject with
  `ISOTAPE_WORKER_START_FAILED`, once: so do it before your first run. The same can happen if the system has no more
  descriptors at that moment. The first input of a service that comes before any worker process is up goes through the
  pipe too, and so do the answers of a run after the first 64 MiB.
- **The bytes stay in the file after the run,** until those of another run in the same process are written over them, or
  the process ends. isotape does not overwrite them. No program can read them, unless it breaks V8 and takes over the
  process: then it can read what is in the file of that process, and still not write to it. For whose bytes those are,
  see [what a tenant can learn](neighbours.md#what-can-a-tenant-learn-about-others).
- **Through the pipe** a `Uint8Array` of 64 KiB or more costs no copy in the worker process beyond the one out of the
  pipe, if the rest of the whole message it comes in is at most a sixteenth of its size. With an input, the names of
  modules and host functions are in that message too. So give large bytes alone, or with little beside them.
- **The copy of an answer from the file to the program counts toward `cpuMs`,** as the copy of any other answer does.
  Through the pipe large bytes that come alone cost none, or that of their first 16 KiB at most if the program [reads
  its answers itself](api.md#limits). The copy of an `input` counts toward no limit: it comes before the time of the run
  begins, and is in `usage.waitedMs`.
- A run that waits for its turn costs one copy more, because you may change your array as soon as `run` has returned.

## What happens when the machine runs out of memory?

**Short:** on Linux worker processes end before every other program, and isotape ends one that has more than half of all
memory a little earlier, if less than an eighth is left. On a Mac only isotape does, if macOS reports that the machine
is short. Neither is a limit to plan with. In gVisor only the second is there, and [the whole container can
end](api.md#inside-gvisor).

The [limits](api.md#limits) hold in the worker process, those of each program and that of the whole process, and a
program that has broken out of V8 can pass them. Honest runs can also need more together than there is, and the bound of
one process, [6.9 GiB](api.md#memory-to-plan-for) with the defaults, lies above half of the memory of a machine that has
less than about 14 GiB (22 with `'shared-process'`): there a last resort can come first. Two things outside the worker
process are that last resort, and no limit to plan with.

### On Linux

- **Linux ends worker processes before every other program,** the largest first. When no memory is left, of the machine
  or of a container with a limit, the system ends some program. isotape marks its worker processes to be the first
  (`oom_score_adj` 1000), so other programs stay, and as a rule your service too, if its own `oom_score_adj` is 0 or
  less, as is usual. With a higher one the system may end your service first: it compares memory and adds as many
  thousandths of all there is. Kubernetes gives 1000 to a pod without requests and limits (`BestEffort`), and up to 999
  to one that asks for less than its limits (`Burstable`). Only a `Guaranteed` one gets a number below 0: the same
  request and limit for memory, and for the processor, in each container of the pod.
- The runs in the process resolve `'lost'` (those in a [spare one](api.md#processes-and-keepready) that never was up go
  on in a new process), a `prepare` rejects `ISOTAPE_SETUP_FAILED`, and the reason says that this is often why. A worker
  process cannot take the mark back, also not with a program in it that has broken out of V8.
- **Your service can still end with it.** With [groups of their own](#a-memory-group-for-each-worker-process) for the worker
  processes that is far rarer. Linux may look for the next program to end before the memory of the first is
  free, and that can be your service, or another tenant's worker process. We tried it on Linux 7.0 with 500 MiB for a
  service and two tenants, one of which filled the memory. While the service took new memory all the time, it ended too
  in 3 of 12 tries, and in 5 others the process of the other tenant did. With a little new memory the service stayed in
  all 12, and the process of the other tenant ended in 7. With none both stayed in all 12. The service had an
  `oom_score_adj` of 300. Linux has a published fault of this kind in 6.19.9 to 7.3.9, for containers and other groups
  with a limit: [CVE-2026-157470](https://www.cve.org/CVERecord?id=CVE-2026-157470), mended in 7.3.10 and 7.4. We have
  not shown that this is what we saw, so on every system let something start the service again.
- **isotape can end a worker process that has too much before that.** The [starter](api.md#life-cycle)
  normally checks each worker's memory every 125 to 250 ms. It ends one that has more than half of all
  there is, if less than an eighth is left, and the reason says "short of memory". "All there is" means the machine, or
  the smallest memory limit of the groups (cgroups v2) your service was in when the starter began, such as that of its
  container. A limit of the older cgroups v1 it does not go by, and warns you. One above what your container can see,
  such as that of a whole pod, it does not notice.
- **Which runs are lost may not be fair.** If another program of the machine takes more and more memory, your worker
  processes end before it, one after the other, maybe all. A program that has broken out of V8 can also hold memory
  where no process shows it, and then those of other tenants may end before its own, again and again. A container with a
  memory limit keeps the rest of the machine safe from the service, but not the service from the rest: if the whole
  machine runs out, its worker processes may still end first. So give all containers of a machine together no more than
  it has. Between the tenants in one container nothing changes. To keep one from costing another its runs, give each a
  service in a container of its own.
- **What the starter does not see:** memory that a worker process shares or could share. Shared bytes that programs only
  read are such, and Linux would count them once for each run. What a program writes there is its own, and the starter
  does count that. A program that has broken out of V8 can hide memory in shared places, and then only the first point
  helps. The files in memory for [large bytes](api.md#large-bytes) do not count for a worker process either; isotape
  bounds them on its own. The starter can also miss what a process takes between checks.
- **If your service ends as a whole when the system ends one of its processes,** it does not help that Linux ends a
  worker process first, only that isotape ends one before that. systemd ends the whole service by default: write
  `OOMPolicy=continue` into the unit of your service. Kubernetes does it too with cgroups v2, by `memory.oom.group`.
  Where systemd-oomd watches your unit, it also ends all of it at once. See [Before you go
  live](../README.md#before-you-go-live).
- **A warning with the code `ISOTAPE_MEMORY_NOT_WATCHED`** (`process.on('warning')`, by default on your service's error
  output) says that one of the two cannot be on this system or is weaker, and why. For example `/proc` may be read-only,
  or hide processes (`hidepid`, or `ProtectProc=` in a systemd unit), your service may have an `oom_score_adj` above
  500, or it or its container a limit of cgroups v1. It comes once for each kind, and if you use isotape in several
  threads of Node, once in each. Programs run all the same.

### A memory group for each worker process

When your service and its workers reach a shared memory limit, Linux may end any of them.
**[`memoryGroups: true`](api.md#a-limit-around-your-service) asks for a memory group (cgroup v2) for each worker
and one for all workers together.** This leaves room for your service and can keep one worker from costing another
its runs. If your service [grows quickly](#what-else-is-there-to-know), Linux can still end it or a neighbour.
The option is off by default because it can also [end workers sooner](#when-can-a-group-end-a-process-that-would-go-on-without).

What it gives, tried with 500 MiB for a service that takes new memory all the time, a second process with 60 MiB, and one that
fills all it can. isotape's starter ran them, with small programs in place of the workers, half of the tries with memory of its own and half
with files in memory:

| | the service ended | the second process ended, where the service did not |
|---|---|---|
| without groups, Linux 7.0 | in 18 of 80 | in 48 of 62 |
| without groups, Linux 6.8 | in 0 of 80 | in 59 of 80 |
| with groups, Linux 7.0 and 6.8 | in 0 of 160 | in 0 of 160 |

#### When can a group end a process that would go on without?

An honest process that has little can be among them.

- **When less than the last part is left.** All worker processes together end before a limit is full: a thirty-second part of it is kept for your service,
  16 to 256 MiB. On a machine without swap the machine is such a limit too: 32 MiB of 1 GiB, 128 of 4 GiB, 256 of 8 GiB and more. If other programs
  leave less than that of it, worker processes end one after the other. Without groups they go on until the
  machine is full. In a container of 600 MiB without swap, three processes with 560 together: one of
  them ended in each of 48 tries, and in none of 48 without groups.
- **When a process takes much at once and little is left.** Until isotape looks again, a process may take half of what is left above that
  part. So one that grows fast ends while there is still two or three times that part. In a container of 2000 MiB,
  where 62 are kept, two processes had some 930 each and 126 were left: the one that took 50 more at once ended in 6 of 6 tries, and in none of 6 without
  groups. A process that starts when your service has grown into the kept part gets nothing beyond what it has, and ends as soon as it needs more.
- **When one process takes nearly everything,** with one program or several. It ends at 380 MiB instead of 448 in a container with 500, at 820
  instead of 948 with 1000, and at 1688 instead of 1944 with 2000. That is the eighth that isotape keeps free.
- **When your service takes much at once** while the worker processes have nearly all. One of them ends for it, and that can
  be the one of an honest tenant. With 500 MiB, two processes with 190 each and a service that took 200 at once, the process of the second
  tenant ended in 67 of 80 tries with groups and in 59 of 80 without, on Linux 7.0. The service ended in none with groups, and in 20 without. On Linux 6.8 it
  was 26 and 34 of 80, and the service stayed in all.
- **When your service once had very many files open.** Linux keeps the names of files and gives them back when memory is needed, but not of those that are open. isotape
  only knows how many your service has had open at the same time, connections included, and counts names for so many as taken: up to 40 MiB after more than 16,384, 80 after more than 32,768, and twice as much each time that number doubles. In a
  container of 500 MiB, with 80 MiB of names and two honest processes that grew to 130 each, one ended in 6 of 6 tries, and in none of 6 without groups
  ([#445](https://github.com/rifty-labs/isotape/issues/445)).
- **When a process of your service has much memory that it has marked as free** (`MADV_FREE`, as the allocator jemalloc does in some addons). Linux takes
  it back when it is needed, and isotape counts it as taken, because Linux does not say which of it is in use again. In a container of 600 MiB with 180 of such memory
  and two honest processes that grew to 180 each, one ended in 3 of 6 tries, and in none of 6 without groups. Without swap other programs of the machine
  can bring that about too, and with swap for a process that has more than half of its container.
- **On a machine with ZFS and without swap,** if it has 8 GiB or less. The cache of ZFS counts as taken there, though it would shrink. We have worked that out and
  not tried it ([#445](https://github.com/rifty-labs/isotape/issues/445)).
- **Before Linux 6.16, when a process reads files** at the moment your service takes much, so that the limit falls. Linux
  counts what it is still reading and cannot give it back yet, and it does not wait. We saw it with Linux 6.8, in 3 of 640 tries with a small program that
  read 60 MiB, four at a time. Your service hears "often the system does that because no memory is left". Worker processes read no files once they
  run, so it should be rare. [#439](https://github.com/rifty-labs/isotape/issues/439) has the traces.

The start of a process takes longer too: the first run of a new tenant 13.0 ms instead of 12.5, and those of 16 new tenants at the
same moment 80 ms instead of 68 (medians, a machine of GitHub with Linux 7.0). A run in a process that is there costs the same.

#### When should you switch it on?

- **Yes, if the end of your service is worse than that of a worker process:** it has connections or work of its own to lose, runs code of
  strangers, and stands in a container or unit with a memory limit and no swap.
- **Rather not, if memory is always nearly full,** other programs fill the machine, or your service takes hundreds of MiB at once: give it
  more room first. Nor if your service has tens of thousands of connections and its container little memory.
- **Not beside swap.** There it does nothing but warn, see [below](#which-limits-count).

Switch it on for each `Isotape` of a service or for none: the processes of one without it count as part of your service for the others. And let something
start your service again [in any case](../README.md#before-you-go-live).

#### Who can have them?

Besides the option it takes three things, and hardly anybody has them without a setting: your service may divide its group, Linux may
move nothing of it to swap, and there is a memory limit around it. A machine without any swap has the last two by itself.

| How your service runs | Groups | What brings them |
|---|---|---|
| `docker run --memory 6g` | no: the container may not divide its group, and may use as much swap again | `--memory 6g --memory-swap 6g --security-opt writable-cgroups=true` |
| Podman, the same | no, for the same two reasons | `--memory 6g --memory-swap 6g --security-opt unmask=/sys/fs/cgroup` |
| a systemd unit with `MemoryMax=` only | no, for the same two reasons | `Delegate=yes` and `MemorySwapMax=0` |
| by hand on a machine, with swap or without | no: nobody has said that it may divide its group | the line "by hand" below |
| a container or unit without a memory limit, on a machine with swap | no: the limit is missing too | the same as above, the limit included |
| Kubernetes | no: a container may not divide its group. Swap is off, unless somebody has allowed it on the node (`LimitedSwap`), and then a `Guaranteed` pod still uses none | a setting of the node, see below |
| a container with [gVisor](api.md#inside-gvisor) | no: gVisor writes down the limits of groups, and nobody is held to them | nothing. `memoryGroups: true` changes nothing there but for the warning |

On a machine without any swap the first of the three is enough. Swap that lies in memory, such as zram, counts as swap.

#### Which limits count?

A limit counts for the worker processes only if nothing within it can be moved to a disk. On a machine without
swap that is each one, the machine too. On a machine with swap it is that of your container or unit, if it allows no swap, and of a group around it that
allows none either. The machine and what is further out do not count: when other programs fill the machine Linux moves theirs to the disk, and nobody of yours has to end. If the
machine is really full, swap too, all is as without groups. Only the size counts: `MemoryMax=4G` on a machine that has 3.8 GiB is 3.8 GiB, because
what may not go to the disk has to stand in memory.

Why none beside swap? A full container goes on there, because Linux moves memory to the disk. With groups a process met its limit
instead: we saw an honest one end in 3 of 24 tries with Linux 7.0, and in none without groups. A service that has to answer fast is better off
without swap in any case: two tenants that take all they may, and pass no limit, can have much of your service moved to the disk, and
it becomes slow for as long as they like. isotape looks before it makes the groups, and at each look at the memory after that: if swap is
switched on later, for the machine or for the container, the limits in which it can be used stop to count.
If none is left, the groups stay but lose their limits. A starter that joins groups in that state reports the same
problem as one that saw the change.

#### How do you know, and what can you change?

**Listen from startup.** Install the [warning handler](api.md#a-limit-around-your-service) in each Node thread that
uses isotape. The constructor starts nothing. The first worker can start for `run` or for a `prepare` that misses
the cache. Keep listening between runs too. After the first run starts, isotape can start a
[spare worker](neighbours.md#for-the-spare-process) in the background. Limits can also change while workers run.

**`ISOTAPE_NO_MEMORY_GROUPS` covers three cases.** The message says which and why.

- isotape could not set up groups at all, including on macOS. Programs can run as without the option.
- A worker got no group of its own. It shares `isotape-workers/common` with others that got none.
- The groups are there but [no limit counts](#which-limits-count) any more.

Each kind warns once per loaded copy of isotape in a Node thread, across all its `Isotape` instances. A different
kind can warn again with the same code. A new instance does not reset this. Node delivers warnings asynchronously,
without identifying the instance, tenant or run. Do not assign one to the run that happened to finish next.
`--disable-warning=ISOTAPE_NO_MEMORY_GROUPS` silences Node's own output for this code. The listener still runs.

**If you require groups, withdraw readiness on any of these warnings.** Alert the operator with the message, fix
the setting and check again in a fresh service. A warning does not stop work. There is no success event, and
neither a quiet log nor a successful run proves that a worker has a limit.

**Check on Linux.** From the repository after `cargo build -p isotape-worker`, run
`node packages/isotape/test/service-in-groups.ts yes` in the intended unit or container with the settings below.
To check the warning, try the same command with `no Delegate=yes` instead of `yes` in a systemd unit with
`MemoryMax=6G` and `MemorySwapMax=0` but no delegation. The test runs two instances and expects one warning there.

To check a live worker, find its PID under the starter while a program runs. From the service's namespace, read
the `0::` line of `/proc/<pid>/cgroup`. Look up that path under `/sys/fs/cgroup`. Expect a folder under `isotape-workers`,
outside `common`, with the PID in `cgroup.procs`. Check that `memory.max` in both that folder and `isotape-workers`
gives a number of bytes. The value `max` means that level sets no hard limit. An empty folder or one holding
`isotape-next` can already exist for a future worker. These checks describe only the workers you checked at that moment.

**What to change:**

- **systemd:** `Delegate=yes`, `MemoryMax=` and `MemorySwapMax=0` in the `[Service]` part of the unit, and no
  `ProtectControlGroups=yes`. Keep `OOMPolicy=continue`.
- **Docker, from version 28 on:** `--security-opt writable-cgroups=true`. It lets the container divide its own group, and
  not change its limits. And `--memory-swap` with the same number as `--memory`: that is no swap.
- **Podman:** `--security-opt unmask=/sys/fs/cgroup`, and `--memory-swap` as for Docker.
- **Kubernetes:** the runtime of the node has to allow it. With containerd that is `cgroup_writable = true` for a runtime in
  its configuration, and a `RuntimeClass` for it, which your pod names; [Google's
  cloud](https://docs.cloud.google.com/kubernetes-engine/docs/how-to/writable-cgroups) has a setting for it. The container
  has to run as root: with `runAsUser` it was refused when we tried it, with containerd 2.3.4. A [field of the pod
  itself](https://www.kubernetes.dev/resources/keps/5474/) is planned.
- **By hand, on a machine with systemd:**
  `sudo systemd-run --pty --same-dir --uid="$USER" -p Delegate=yes -p MemoryMax=4G -p MemorySwapMax=0 "$(command -v node)" service.js`.

A unit of a user's own systemd (`systemctl --user`, `systemd-run --user`) gets none, also with `Delegate=yes`: systemd
does not say there which groups it has handed down (tried with version 255).

**When isotape keeps its hands off,** though it could make groups: if the group has a process that your service neither
comes from nor has started, if somebody else has made groups in it, or if nobody has said that it is for your service to
divide. The warning says which. So start one service in a container, and not several beside each other from one script or
by `node:cluster`: isotape cannot know whose the others are. Several `Isotape` in one service share the groups, and so does
a service that yours starts. They stay when the first one closes.

#### What does it do to your service?

- **Your service normally moves into `isotape-service`** along with its parents and children. Linux requires an
  empty parent group to divide memory among its children. With systemd's `DelegateSubgroup=` the service can
  stay in that subgroup. The original limits still apply to all. In `isotape-service`, isotape also keeps copies
  of `memory.max` and `memory.high` up to date because Node looks there for `process.constrainedMemory()` and
  the size of its heap. After the last starter closes, raising the outer limit leaves the old copy in force
  until a new `Isotape` with `memoryGroups: true` starts a process.
- **Two extra helpers** once a starter sets up groups. `isotape-groups` makes and removes the groups. It ends after the last worker
  process, also when your service is killed. If somebody kills the helper, the starter can use a group it
  already has. When a new worker has to share `common`, the starter reports it. The other helper,
  `isotape-next`, waits in a group to become a worker. It is separate from the pool's spare worker and can be
  there even with `keepReady: 'nothing'`.

#### How much may a worker process have?

Half of all there is, or more as long as an eighth of all stays free. isotape goes by
that without groups too, but there it checks periodically, and here Linux holds it at once, whatever the memory is
made of. All worker processes together may have what your service leaves, but for a thirty-second part of all, 16 to 256 MiB.
When they come within the same distance of that, each may still take half of what is left until there: so the one that wants
more ends, and not a larger one beside it. If your service grows into that part, isotape ends the worker process that has most, also one that takes nothing
more, and the next one only when that did not help. What Linux keeps of files and of their names counts as left here,
because it gives that back when it is needed. Not the names of what is open, such as sockets: those it
cannot give back.

#### What else is there to know?

- **What a `'lost'` result tells you.** "It wanted more memory than one process may have here now" means the
  worker's own group recorded an out-of-memory event. "Short of memory" means isotape ended a worker under
  memory pressure. Neither tells you which run was responsible. A plain `SIGKILL` with "Often the system does
  that because no memory is left" does not even establish that memory ran out. The worker's own group may
  already be gone when you get the result. Check the kernel log and track `oom` in
  `isotape-workers/memory.events.local`. An increase means the workers together hit their limit. It cannot
  tell you whether that caused this loss. When workers together fill their group Linux can end more
  than one. Of three that wanted 40 % each, one to three ended when we tried it with Linux 7.0, with isotape and without.
- **The service can grow faster than the limits change.** The starter checks limits at each worker start
  and schedules checks 125 to 250 ms apart while workers run. A slow start or a service that stops reading
  the starter's replies can delay the next check. If two processes of an attacker that has broken out of V8
  fill more than about a tenth of all memory between checks, and one hides
  what it has, another tenant's process can end. With two `Isotape` in one service that can happen a little more easily,
  because each sets the limits of its own processes at its own time. And if your service itself takes more than that thirty-second part in that
  time, while the worker processes have all they may, Linux chooses among all again. With 500 MiB, two processes with 190 each and a
  service that took 200 at once, it ended the service in 3 of 1320 tries. Without groups it did in 182 of 560 with Linux
  7.0, and in none of 560 with 6.8. Then it often ends both processes, with groups and without. Garbage counts too, until V8 collects it: a service in Node that made a new `Buffer` of 8 MiB
  each millisecond had between 19 and 132 MiB. In a container with 700, beside a program that takes all it can, it never ended
  in 50 tries with groups, and the process of another tenant did in 4. Without groups the service ended in 34 of 50, and that
  process in 6 of the other 16 (Linux 7.0).

### Whose runs are lost then, on Linux?

- *In the default placement without memory groups* isotape ends a process for memory pressure only if it has more than half of all
  memory. Other tenants may have used up the rest, but they cannot make it choose a process that has less. The system
  itself, when nothing is left, takes the largest process, and not the one that asked last. So a tenant whose process
  grows fast, or many tenants together, can cost a neighbour with a larger process its runs.
- *In `'shared-process'`* it is always the runs of all tenants in that process. One tenant can bring that about without
  passing a limit, again and again, if its runs together may hold more than half:
  `maxRunsPerTenant × (heapMiB + buffersMiB)`, with the defaults 8 × 256 MiB = 2 GiB, so with 4 GiB of memory or less.
  To `heapMiB + buffersMiB` add the `byteLength` of each handle of [shared bytes](api.md#shared-bytes) a run gets: what
  a program writes there is a copy of its own, and counts toward no limit. What [no limit
  counts](#how-are-buffers-counted) comes on top, and the working memory of V8, see [memory to plan
  for](api.md#memory-to-plan-for). Lower these options, give fewer shared bytes, or give the service more memory.

### On a Mac

- **A last resort against a process that takes too much memory.** The starter looks at the memory of each worker at
  least four times a second, but not while your service stands still with many starts under way. It ends one that has
  more than half of what the machine has, if macOS also reports that the machine is short of memory. The runs in it
  resolve `'lost'`, a `prepare` rejects `ISOTAPE_SETUP_FAILED`, and the reason says "The machine is short of memory". It
  is no limit to plan with: use [`limits`](api.md#limits) for that. Honest runs can have much together too: see the last
  point here. Until macOS reports it, a process can have more, and many processes together can have more than the
  machine has. [On Linux](api.md#when-memory-runs-out) the system helps too, here it does not.
- **Code that has broken out of V8 can hide memory from this,** with one call. So this helps against code that takes
  much without care, not against code that knows of it. No program inside V8 can. But code that runs natively in the
  worker process can put memory where neither of the two numbers isotape asks for shows it, and so fill the memory of
  the machine until the system or you step in ([#101](https://github.com/rifty-labs/isotape/issues/101)). If your
  service has to exclude that, run it on Linux with [such a limit](api.md#a-limit-around-your-service), or on macOS in a
  virtual machine.
- **On a Mac that is short of memory** isotape [ends a process](api.md#macos) that seems to have more than half of the
  machine's. Honest runs can reach that together: with the default limits 16 of them may take 4 GiB, half of a Mac with
  8 GB. And macOS counts [shared bytes](api.md#shared-bytes) again for each run that reads them: 32 runs with the same
  512 MiB seem to have more than 16 GiB. As long as the machine has enough, nothing happens. When it is full, of this
  process or of something else, such a process is ended, and in `'shared-process'` every tenant's runs in it resolve
  `'lost'`. So if one tenant's runs may take that much together, it can do this to all others again and again. Lower
  `maxRuns`, `maxRunsPerTenant` and the limits to make it rare. As an estimate, add up for each run its `heapMiB`, its
  `buffersMiB` and the `byteLength` of each handle it uses, each handle once more for the process, and the rest of what
  a process takes, see [memory to plan for](api.md#memory-to-plan-for). In the default placement a tenant can lose its
  process too when another one has filled the machine, but only if its own runs alone seem to have more than half.

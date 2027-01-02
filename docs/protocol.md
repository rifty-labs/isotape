# Wire protocol

What the service (Node, TypeScript) and a worker process (Rust) write to each other. For people who
change either side; a user of isotape never sees it. Code: `packages/isotape/src/protocol/` and
`crates/isotape-protocol/`. Both sides check `crates/isotape-protocol/vectors.json`.

All numbers are little-endian. `u32` is 0 to 2³²−1. A **varint** is a `u32`, 7 bits a byte, lowest
first, the top bit set on every byte but the last; at most 5 bytes.

## Trust

A program that broke V8 owns its worker and writes to your service what it likes. So any bytes
give a message or a named error: never a crash, an endless loop, or more memory than the limits of its
runs allow. The worker reads as strictly.

After the first error the connection is over. The service throws `ProtocolError`, believes nothing
that follows, ends the process, and its runs are `'lost'`. Messages complete before the error stand.
There is no way to find the next good byte, and no reason to look for one.

## Frames

Many runs share one pipe. A **message** has a kind, an id (the run or object it is about) and a body.
It travels in one or more **frames**:

| Bytes | Field | |
|---|---|---|
| 0–1 | kind | |
| 2–3 | length | payload in this frame, up to 65,535 |
| 4–7 | id | |
| 8–11 | total | length of the whole body, up to 2032 MiB; to the worker more is `too-large` |
| 12… | payload | |

- `length = total`: the message is whole.
- `length < total`: a piece. Pieces with the same kind and id make one message, in order; each repeats
  the same `total`. An empty piece, a different `total`, or more bytes than `total` is `bad-frame`.
- **Between two pieces any other frame may come.** That is how a large input does not hold up other
  runs. Writers cut at 65,524 bytes, which with the header is 64 KiB, about what a pipe takes at once.
- A whole message may overtake the pieces of one with the same kind and id. Two messages in pieces
  with the same kind and id go one after the other.
- **The reader asks for the limit of this kind and id at every header, before it makes room.** The
  service knows it for each run, from `valueBytes` and `outputBytes` (see [size](#size)). A `total` over
  it is `too-large`.

Why `total` in every frame: the service makes room once, within a limit it set itself, and never
copies to grow. For messages of several frames the worker makes room for all of it at the
first one, but for 128 MiB at most; past that the room grows with what arrives, to at most twice that. Memory
nobody has written to costs next to nothing.

## Messages

| Kind | To the worker | Id | Body |
|---|---|---|---|
| 1 | `hello` | 0 | the 8 bytes `isotape\0`, then the version as 4 bytes: 3 |
| 2 | `start` | run | varints tenant, environment (0: none); a byte, what the worker may make ahead for the next run like this one: `0` nothing, `1` auto, `2` everything, see [`keepReady`](api.md#processes-and-keepready); varints `heapMiB`, `buffersMiB`, `cpuMs`, `wallMs`, `outputBytes`, `valueBytes`, `hostCalls`, text of the code; varint count, then for each module its name and varint text; varint count, then the names of the host functions; 0 to 7 bytes 0 up to an offset that is a multiple of 8; the input, a value |
| 3 | `answer` | run | varint call, then `0` value, or `1` message code, or `2`: failed, and the program learns no more |
| 4 | `cancel` | run | |
| 5 | `prepare` | run | varints `heapMiB`, `buffersMiB`, `cpuMs`, `wallMs`; the setup code; varint count, then for each module its name and source. Of its output, 1 MiB is sent, the rest dropped as over `outputBytes` |
| 6 | `text` | object | source of a program or module |
| 7 | `bytes` | object | shared bytes |
| 8 | `environment` | object | a state, as outcome 6 gave it |
| 9 | `release` | object | |
| 10 | `load-ahead` | object | varints `heapMiB`, `buffersMiB`. The worker loads this environment now, for a first run with these limits and `keepReady` `2`. At most once, and before any `start` or `prepare`; else it is `out-of-order`. If the isolate cannot be made, for the bounds of [`keepReady`](memory.md#how-does-an-environment-stay-loaded), nothing happens |

| Kind | To the service | Id | Body |
|---|---|---|---|
| 1 | `hello` | 0 | the same as above |
| 17 | `unavailable` | 0 | `0` sandbox or `1` other, then a text. Instead of `hello`: the worker cannot run programs |
| 18 | `call` | run | varint call, varint place of the function among the names in `start`, the argument, a value, which may begin with [its longest bytes](#the-longest-bytes) |
| 19 | `ended` | run | the outcome; output and errors, each a varint length and bytes; a byte, the sum of `1` if output was cut, `2` if the thread of the program goes on, `4` if calls still waited for `hostCalls` or `valueBytes` and are never sent, `8` if the thread makes compiled forms now (see "Forms"), and `16` if it gives back what the program held (see "Large programs"); three times in milliseconds, each a double: how long it waited in the process until its code began or was given up, then wall and processor time of its code (up to 5 seconds in which the code [stood still](neighbours.md#for-an-isolate-made-ahead) for an isolate made ahead count as waited); with `4`, the number of these calls, a varint above 0. `2` and `4` exclude each other: nobody can count the calls while the thread goes on |
| 20 | `leaving` | 0 | |
| 21 | `worn-out` | 0 | varint tenant, or 0 if none is known to have done it, see "Worn out" below |
| 22 | `taken` | run | varint: bytes of answers the program was given since the last `taken` of this run, at least 2 MiB. The whole body of each `answer` counts, and nothing beside it: not long bytes that are in [the file](#the-file) |
| 23 | `back` | run | |

Names, texts and sources are strings as in a value, without a tag. A *code* is `0` for none, `1` and a
string, or `2` and a double. The outcomes:

| | Outcome | Content | Of |
|---|---|---|---|
| 0 | finished | the result, a value, which may begin with [its longest bytes](#the-longest-bytes) | run |
| 1 | error | name, message, stack, code. Texts of at most 8,192 units; the worker cuts them | both |
| 2 | limit | `0` memory, `1` cpu, `2` wall, `3` value, `4` process-memory: the programs of its process held too much together, and this one was chosen to stop, `5` the same, but they are of several tenants, nobody can say whose doing it is, and all had to stop | both |
| 3 | cancelled | | both, after `cancel` |
| 4 | input too large | nothing of the program ran: there was no room for the input and what else has to be there first. So it can come with a small input or none | run |
| 5 | limits too small | varints: the least `heapMiB` and `buffersMiB` for this environment | run |
| 6 | environment | varint length, the state | `prepare` |
| 7 | cannot be kept | a text: what the setup left | `prepare` |
| 8 | not begun | nothing of it has begun or will | both, after `leaving` or `worn-out` |
| 9 | no room | nothing of it has begun or will: programs that go on there have the heap it needs, or have left it in pieces that are too small | run, if there was another one in the process while it was |

**Start and end.** Both sides send `hello` first, but a worker that cannot run programs `unavailable`; the service need not wait for the worker's before it
sends more. To one with `--ahead` it sends nothing before that: its runs may go to another process if it is never up,
and must not have begun then. Greeting and version keep their place in every future version, so that two releases that
do not fit say so (`wrong-version`) instead of misreading each other: all but a worker that cannot run programs, which names no version.
Every change of what messages look like or mean raises the number, once for both sides, and a test fails if `vectors.json` changes without that. The
worker sends `hello` when it is locked and ready. If it knows that it cannot be, it sends `unavailable` instead, and nothing more.
So `hello` is the last word about that: `unavailable` says that nothing has run and that the caller may try again, and after
`hello` it could come from a program that owns the process.
If neither comes within about 30 seconds of its start, the
service kills the process, and the runs it was meant for reject with `ISOTAPE_WORKER_START_FAILED`. With `--ahead` it
does so after about 5 seconds, and the runs go to a process started for them, also after an `unavailable`. They do that
only if it never said `hello`. Both times count from when the starter
says `started`: how long it took for that is its own matter, see [the starter](#the-starter).
A time limit of the worker's own would not do: before `hello` it tries out on macOS whether its sandbox lets threads
work, and on a version too new for isotape just that may hang. There is no message to shut
down: the service kills a process it no longer needs, and when the service itself ends, the pipe closes
between or in the middle of messages, and the worker ends. Should a program that owns it ignore that, the
end of the service still ends it, by way of [the starter](#the-starter).

**The process** is started by [the starter](#the-starter) as `isotape-worker serve`: this protocol in on descriptor 0
and out on 1, an environment of only `TZ` and `LC_ALL`. `isotape-worker serve --shared-process` is for programs of
several tenants in one process: their clocks go in steps of 0.1 ms, and no run waits for a program that does not stop
(see "Leaving"). `isotape-worker serve --ahead` is for one tenant that is not there yet: right after its `hello` the
worker makes an isolate, so that the first run does not pay for what V8 does once in a process. No code runs in it, and
messages are taken meanwhile. It stays for the first run, if that has 128 MiB each for heap and buffers, no environment, and may use
what was made ahead. Otherwise it goes when a run is over, or before if the room is needed. The service may send an environment and
`load-ahead` then. That environment takes the place of the isolate: it is loaded when that is gone.
From the moment it is sent one, the process is for a tenant whose first run was called with that environment, or for nobody: whoever breaks V8 can read in a process what it was sent, also after a `release`. So the service
ends such a process when it releases the environment. If the `start` comes before `load-ahead` was sent, that does not follow. A setup is sent only to a process with neither option. With
`--same-turn` after these its programs [do not give way](#which-threads-give-way), and with `--file` after that, descriptor 3 is [the file](#the-file).

**The rules of the sandbox.** Only on macOS. To make them out of their text takes the system longer than all else that a
worker does before its `hello`. So the starter makes them once, when the first worker is under way, and starts each with
`--rules` as the last option. Then descriptor 0 begins with them: their length in bytes, a `u32`, and the rules, in a
form that only this version of macOS knows. A length of 0 means that this macOS makes them only together with the lock:
then each worker does that for itself. The starter writes them before it gives the pipe away, so nothing of the service
can come before them. The worker reads just that much before its lock, and the first message after it. More than 4 KiB,
or an end in the middle, ends it with a line. If they do not find room in the pipe, the starter ends the worker and
refuses the order at once, with `ENOBUFS`: a worker would take what is missing from what the service sends.

Descriptor 2 is for people, one line about why the process ends. The service reads it as hostile text, and kills a
process that writes more than 64 KiB there. It has to read it: if nobody does and the pipe is full, a worker that has
lost a program waits with its line and never sends `leaving`. It still ends 10 seconds later.

**Heap.** All heaps of a process share 4 GiB. A run's share is its `heapMiB`, 48 MiB that V8 may take beyond
it while it stops the program, and what the state it starts from wastes there; the shares together are at most 3584 MiB. What a state wastes
is in its first 48 bytes: bytes 32 to 40 say what its objects take, and 40 to 48 how many addresses that takes, both as little-endian numbers. The
difference is wasted, and nothing if it is negative. The worker refuses a state with more than 632 MiB of that. The service counts a share, rounded up to whole MiB, from `start`
until `ended` has arrived and the answers under way to the run are written, and gives a process no run that does not fit. In the worker a share comes back when the isolate
is gone. That is a little after `ended` was written. If the program did not stop when told, it is a little after its
thread is back, and if that is lost, only the end of the process gives the share back: see "Leaving".
So a `start` that fits once those are back waits for them, and its times start after that. A `cancel` ends the wait at once. A
`start` that does not fit even then is a bug of the service, and the worker ends loudly.

A program can take more of the 4 GiB than its share while nobody needs that, and only the worker sees it. A run never waits
for that program. The worker begins each run whose share is free and that finds a large enough piece, whichever came first, and otherwise:

- It waits for the isolates of runs that had ended before the worker read the last of this `start`, as above.
- If programs that go on have more than their shares, and nothing else is about to come back, the run ends as "no room" at once.
- V8 closes pages late that nobody needs any more, and an isolate of a run that ended later may be on its way out. For these a run
  waits 250 ms and then ends as "no room". The isolate made ahead of the next run goes for
  that too, and is waited for in the same way, also if a state is still being loaded into it. If no program goes on, nobody else could have the pages, and it waits for them without that bound.
- If there is room, but no free piece of the 4 GiB is as large as the run's `heapMiB`, or 1 GiB if that is less, and 256 KiB more, the run
  ends as "no room" at once. It waits for that only while the isolate made ahead is on its way out, 250 ms at most, and for the isolates of runs that had ended before, as above. Once no other isolate of a run is
  there it begins all the same.
- ⚠️ The 250 ms do not hold today if no program goes on and the isolate of a run that ended later is in the way: it has the
  share of the run, or no free piece is large enough, or a thread that did not stop takes more while the run waits. Then the
  run waits until that is gone: mostly some milliseconds, and after a program that does not stop about 4 seconds from its
  `ended` on, or somewhat more. Among strangers the process of such a program is `leaving` at once
  ([#535](https://github.com/rifty-labs/isotape/issues/535)).

Once a run was read, no program there gets more than its share if that is in the way of the run. The service gives the run to
another process, see [there](neighbours.md#for-room-in-the-heaps-because-of-a-program-that-goes-on). As long as a run goes on that was there then, later runs go to the one that said "no room" only if there is no other, but they do
not wait: only the worker knows whether they have room. After the second time, with "not begun" counted as well, a run gets a process that
is given nothing else, and after the first "no room" if all runs of the process are of one tenant. There, or if no other run was in the
process for as long as this one, "no room" is `out-of-order`: a worker that a program owns could send a run around without end.

**Leaving.** The `ended` of a program that does not stop when told comes one second after the stop, with its
limit, and says that the thread goes on. Mostly it comes back: V8 was collecting garbage, or the machine was busy. Then
the worker says `back`, with the id of the run, once the isolate is gone too. That of a setup stays, and the process ends. Until the thread is back no run begins whose `start` came after that `ended`. A thread that is not back 5 seconds after the stop, or has worked for 0.9
seconds since, full collections of garbage not counted, is lost, and its process has to end. With `--shared-process`
it is lost when its `ended` comes: else a tenant could make all others wait again and again. That `ended` is also all that tells the
service whose program it was, and the next runs of that tenant get [processes of their own](neighbours.md#by-a-program-that-does-not-stop) for a while. The worker says
`leaving`: give me nothing more. This can come before the `ended` of that run or after it. The other runs go on.
A `start` or `prepare` that was under way when the worker wrote `leaving` is no error: the worker does not begin
it and ends it as "not begun", and the service gives it to another process, which nobody notices. After the second
time that is a process that is given nothing else, so the service takes a third for a mistake. The service
ends the process as soon as nothing is left in it. The worker does not do that itself, since more may be under
way to it; but 10 seconds after `leaving` it ends in any case, and what has not finished is lost.
For a thread that is lost `back` never comes. Until `back`, or until the process has ended, the service counts the
program toward `maxRunsPerTenant` of its tenant. A process that says neither `back` nor `leaving` within 10 seconds of
such an `ended` is late. One that says `leaving` is late 10 seconds after that or 15 after the `ended`, whichever comes first. By default the
service looks once a second. It ends a process that is still late when it looks again, half a second later or more: normally within 2 seconds.

**Forms.** After the second run of a text the worker makes the compiled form that the next runs start from, on the thread of that run.
It notes that a text came only after the `ended` of that run. So a run that comes right after may end before that, and then one of the next runs makes the form.
Nobody waits for it: `ended` comes before, with outcome 0 and the flag `8`, and `back` when it is done. In between the service counts the run toward
`maxRunsPerTenant`, since a thread of the tenant is at work, but not toward `maxRuns`. Other runs begin as always. If the thread
is lost meanwhile, `leaving` comes instead of `back`. A process that does not say `back` within a minute is late and is ended. The flag `8` never comes with `2`.

**Large programs.** `ended` comes before the isolate goes. If heap, buffers and working memory of the program are 16 MiB or more
together, it has the flag `16`, whatever the program ended with, and `back` comes when the isolate is gone and the share of the heap is back. Until
then the service counts the run toward `maxRunsPerTenant`, but not toward `maxRuns`, as for forms: else a tenant could have a second program in
memory for each of its places. Below 16 MiB there is no flag and no message more. The flag never comes with `2`, nor with an outcome that says that nothing
of the run has begun: 5, 8 or 9. It can come with `8`: then one `back` comes for both. As for forms, a process has a minute for it. It takes no longer than a stop of the process would: the
service may end it at any time if nothing else runs there, for the process of another tenant.

Before `leaving` the worker says on descriptor 2 why: one of these names, a colon and the same in words, a fixed
text for each. A process says it once: for the first thread that is lost, and of two lost at almost the same
moment, for either.

The worker can also say `leaving` without a program that is lost: V8 can run out of memory while it makes an isolate
in which no program is yet. That is one [ahead of the next run](api.md#what-a-run-costs), the one that `--ahead` asks for, an empty one that
makes V8 give back memory, or that of a run without a state. Then the name is `out-of-memory`, and no `ended` belongs to it, unless it was made
for a run: one that was about to begin ends as "not begun", and one whose program needed the memory with the limit `memory`. All else is the
same. If the system itself refuses V8 the memory, or no other isolate is in the process, the worker can end without `leaving`.

| Name | What the program did |
|---|---|
| `out-of-memory` | its heap was full inside a function of V8's own, and that function needed more. Or it needed more working memory there than a program may hold, or was told to stop and needed more than all of the process may hold, see [working memory](memory.md#what-is-working-memory). Or it was told to stop and went on filling its heap with what the other programs may need |
| `array-too-long` | it asked for an array longer than V8 can make |
| `stack-full` | it filled the stack inside V8's own code, such as with modules that export each other's names |
| `did-not-stop` | it was told to stop, and its thread was not back in time. Also when it was told so because its heap or its working memory was full, and a function of V8's own, such as `JSON.parse`, went on filling it |
| `unknown-owner` | nothing: V8 keeps too much code for calls from WebAssembly to JavaScript, and most of it was made when no program ran, so there is no tenant that `worn-out` could name. That is a mistake in isotape, and none is known |

**Worn out.** Programs that are gone can leave too much in V8 that it never gives back. So far that is the types
that WebAssembly modules define, the code V8 makes for calls from WebAssembly to JavaScript, and working memory.
Then the worker says `worn-out`, maybe when no program runs any more: give me nothing more. No program is lost,
and the worker has no deadline: the runs that have begun have all the time of their limits. What was under way
begins too, or ends as "not begun" if the types are used up: V8 has room for those of the programs that run, and
for no more. The service ends the process as soon as nothing is left in it. If a program is lost
later, `leaving` still comes, and the 10 seconds begin then. If most of the code is from a time when no program ran, `leaving`
comes instead, with the reason `unknown-owner`: there is nobody to name.

It also comes when a program found no room for its [functions of WebAssembly](api.md#webassembly) because of others, or when V8 has far more
places for them open than programs need. It comes once for both. What was under way begins too. `tenant` is the one that has more of
the table than all others together, or in the second case has wasted more, see [there](neighbours.md#can-a-tenant-wear-out-processes). If none has,
`worn-out` comes without a tenant.

The worker also sends `worn-out` for the memory of the whole process, see [its bound](api.md#a-whole-process-has-a-bound): with `--shared-process` when it is near its bound,
and in any case just before it stops all its runs because it is past it. With `--shared-process` these then end at limit `5`. The service gives each run of
a tenant that ever had one there a process of its own for a while, see [there](neighbours.md#by-the-memory-of-the-process).
When half of [the addresses for buffers](neighbours.md#by-the-addresses-for-buffers) are taken, `worn-out` comes without a tenant in every
placement, once. If the worker then has to stop all runs, they end at limit `4`, or `5` with `--shared-process`.

`worn-out` names a tenant by its number in `start`: the one whose programs have left the most of what is too much, all
of them together. It may have no program there any more, and the last bit may be another one's. 0 is no tenant: it comes when
nobody can say whose doing that is, as for the memory of the whole process, for its addresses, and sometimes for the functions of WebAssembly. Where the process is for all
tenants, the service gives each run of that one a process of its own until this one is gone, see [there](neighbours.md#can-a-tenant-wear-out-processes).
A worker may only name a tenant that it was sent, in any `start` since it began, or 0. Any other number is `unknown-tenant`.
It can come more than once, for more than one reason, with 0 or with a tenant. The first tenant that is named counts.

**Numbers of tenants.** All runs of a tenant have the same number, also if it has been away, and two tenants of a
process have different ones, unless their names give the same number and one of them is no longer there. 0 stands for no
tenant, and the service gives it to none. The worker adds up by it what a tenant's programs
hold and what they have left. The service makes it from the tenant's name and a key that it chooses when it starts, 32 bits
in all: so it needs no list of the names of all that ever came, and a name says nothing about the number. For each process
it keeps the numbers of the tenants of which it has sent a run there, for as long as the process lives, to check `worn-out`.
After 50,000 of them the process gets no more runs. It goes on with those it has, without a deadline, and ends when they are
over. Two names can give the same number, though hardly ever. If both tenants are in a process at a time, the second one gets
the next number there that no other tenant has had. So, just as rarely, a tenant has another number in another process, or
when it has been away.

**Ids of runs.** The service counts up, and begins again with 1 after 2³²−1. The id of a run is free once the service
has read its `ended`, and `back` if that is to come, even if an answer to it is still being written: the worker drops what
comes for a run that has ended. The id comes again only after some four billion runs in this process, long after such an answer. A service that
uses ids again sooner first has to write to its end what is still on its way to the old run, answers and a `cancel`. Else
the `cancel` stops the new run, and an answer reaches it or, if it has no such call, ends the process with `unknown-call`.

**Objects** are what several runs of a process use: texts, shared bytes, environments. The service
sends each to a process once, `start` and values name it by id, and `release` lets it go; runs that
have it keep it. An id means the same in every process and names one thing at a time. After `release` it may
name another one. An id in a value means what it named when the message came, however late the value is
read.

**Setups.** `prepare` has its process for itself: every program would start from what comes out of it, so no
program may have been there. The worker ends loudly if a `prepare` comes after anything but `hello`, or anything
but `cancel` comes after it. The service starts a process for each `prepare` and ends it after the `ended`.

**A state** is 48 bytes of isotape's, then V8's. The 48 are the 8 bytes `isotape\0`; 8 that stand for the version
of isotape and of this format, for V8, how it was built and its flags, and for the native functions a state can refer to; and four
numbers of 8 bytes: what loading it takes of the heap and in `ArrayBuffer`s, what the heap has then, and the addresses
that takes. V8 believes every byte of its part. So the service
sends only what came as outcome 6 from a process it had started for that `prepare`, now or, with `cacheDirectory`,
before it was started again: from a file that only its user can write, in a directory that only its user can change,
checked as a whole in memory. Nothing in its API takes such bytes or gives them out. The 48 bytes find a mistake, such
as a worker that was replaced while the service ran. They are no protection.

**Order.** Frames of different messages may take turns, with three rules for the writer:

- Messages about the same run go one after the other, and so do those about the same object. Only `cancel`
  may overtake an `answer`: a large one must not delay it. Runs and objects are numbered apart: run 2 does
  not wait for object 2.
- A message that names an object goes after the one that brought it.
- `release` goes after every message that names the object.

**Answers wait in the service.** The worker reads on whatever its programs do, and a program that computes takes no
answers. No limit of the run counts those that wait beside it, and in a shared process they would take the memory of all
tenants. So the service sends a run no more answers while 4 MiB of them were sent and not `taken`; the last one may go
beyond. The rest wait in the order the host functions finished, and a call whose answer waits is still in flight. The
worker says `taken` once a program was given 2 MiB, so a run whose answers have less than that in all never causes this message. What it has not
said is always less than the window: the next answer never waits for a word that does not come. The window is each run's
own, and nobody else waits for it. When the run is cancelled or has ended, what waits is dropped. After its `cancel` the
service makes no answers either, and a `call` that crossed it on its way reaches no function. It is no error: it stays
open until the `ended`, so a worker that goes on with them breaks `too-many-calls` in the end.

Both sides count the length of the body, also of an answer whose long bytes are in [the file](#the-file): then that is a few bytes. Those
bytes are in no memory of the worker until the program is given them, and then they count toward its limits. What bounds them is the
file: at most 64 MiB for the answers of one run, whether the program has taken them or not, until no thread reads there any more. The next go by the pipe,
in the body, and count.

Of all this the service gives the pipe little ahead of time: the next frame only while the pipe's buffer in
Node holds less than its high-water mark: 64 KiB, unless your service sets another default for all streams. And
only while the buffers in which that lies count for less than 1 MiB: a small message keeps the whole 64 KiB buffer it was
written into, so a few bytes in each of thousands would keep hundreds of MiB for a process that stops reading. The same
buffer can count more than once, so it may be less that is kept. A buffer that is larger belongs to one message and counts as
64 KiB: the ends of up to 16 large messages can keep more, until the pipe has written them. An answer the pipe was not
given is still a call in flight, so `hostCalls` bounds those.
What waits before that can still be overtaken.

What each side holds the other to, before it acts on a message:

| The service (`Session` in `session.ts`) | |
|---|---|
| `unknown-run` | the id is of no run that has not ended, or its `start` has not gone out whole; for `back`, of none whose thread went on |
| `unknown-call` | the run was not given that function |
| `unknown-tenant` | `worn-out` names a tenant of which the process was sent no run (`WorkerProcess` in `process.ts` checks this) |
| `call-in-use`, `too-many-calls` | the call's id still waits for an answer; more than `hostCalls` wait. A call waits until the pipe has been given its whole answer: so answers nobody reads or takes cannot pile up |
| `too-large` | the arguments of all calls that wait take more than `valueBytes` together; so does the result, or output more than `outputBytes`; `leaving` or `back` has a body; a stored state is larger than the setup's `heapMiB` and `buffersMiB` together |
| `out-of-order` | `hello` or `unavailable` after either; `hello`, `leaving` or `worn-out` in the middle of a message that cannot come any more after it; `ended` in the middle of a `call` or a `taken` of the same run, and any of the three in the middle of an `ended`; an outcome of the wrong kind; a thread that goes on after another outcome than 2, 3 or 4; `cancelled` without `cancel`; "nothing ran" (4, 5, 8, 9) after a `call`; calls that were not sent without a `call` before, since the first always has room; "not begun", or limit `5`, without `leaving` or `worn-out` before; "no room" for a run that was alone there all the time; a second `leaving`; `worn-out` after either; `taken` about a `prepare`, or of more than the answers the pipe was given whole; "limits too small" for a run without an environment, or with needs that its limits meet; anything after `unavailable` |

| The worker (`Session` in `session.rs`; for `prepare`, `read` in `serve.rs`) | |
|---|---|
| `run-in-use`, `unknown-object`, `object-in-use` | an id that is taken, or that names nothing of this kind; a place that is not in the first 256 MiB of [the file](#the-file). One behind the end of a shorter file ends the worker with `SIGBUS` |
| `unknown-call` | the call does not wait for an answer |
| `out-of-order` | a `prepare` in a process that has been given anything else, and anything in one that has a `prepare` |
| not an error | `answer` and `cancel` for a run that has ended: they were under way |

**No body is larger than 2032 MiB.** The worker keeps one in one piece of memory, and V8's allocator, which it uses
for that, ends the process when asked for about 2 GiB at once. The service refuses to send more, as a value that cannot
cross, before anything of the message has gone out. What the worker sends fits: 1 GiB of `valueBytes`, 512 MiB of
output and the texts of an error (`ENDED_ROOM`). A stored state goes both ways and is up to `heapMiB + buffersMiB`; so
`prepare` refuses more than 2032 of both together with `ISOTAPE_BAD_OPTION`. Otherwise a state could be made that no
worker can take.

Both: `no-hello`, `unknown-kind` for a kind that does not go in this direction, and at the end of every
message `trailing-bytes`. An id of shared bytes inside a value, and a place in the file, is checked by whoever maps them, the core.

Why like this:

- **Ids for objects, not hashes.** The service must know anyway which process has what. A number costs
  a byte or two instead of 32, nothing hashes the source at every run, and there is no collision to
  argue about.
- **A text belongs to one tenant.** Where several share a process, each has its own message `text`, also for the same
  source. If they shared it, the first run of one would be quicker when another had run that program before.
- **A text is a message of its own**, not a part of the first `start` that needs it. Otherwise all other
  runs of the same code would wait until the large input behind it had arrived.
- **The input is written at the call of `run`**, when no process is known yet, and later put behind the
  rest of `start` without a copy. That is what the offset, a multiple of 8, is for: its wide strings and long
  bytes are aligned in either place.
- **The end carries output and times**, so that a run without host calls is one message there and one
  back.
- **An answer that cannot be sent becomes `failed`**: the program must not learn what your function
  returned, and the call must not wait forever.

## The starter

The service does not start workers itself. `isotape-worker start <program> <runs>` does: one for each `Isotape`,
started with the first worker, ended by closing its descriptor 0. It runs no program of a guest and does not start V8,
and no message of the protocol above passes through it. The service gives `<program>` as the same file; only tests
give another one. `<runs>` is how many runs one worker may have at a time, see "Threads" below. With `--groups <keepForServiceMiB>`
after them it gives workers memory groups. The amount is a whole number from 1 to 4294967295 MiB. See "Groups" below. Tests alone also say `start <program> <runs> <MiB> <file> <checker>`, which stands in for half of the machine's memory,
for the system's level, see "Memory on Linux" and "on macOS" below, and for the checker, see "The checker"; what comes last may be left out. MiB or runs that are no number end the starter with a
line that says so.

**Orders** come on descriptor 0, each of 12 bytes, three `u32`: what to do, the number of the worker, and the number that
[the file](#the-file) for the worker has among the descriptors of the service, or `ff ff ff ff` for none. The service counts
the numbers of the workers up and uses none again.

| | Order | Answer |
|---|---|---|
| 0 | kill the worker, if it has not ended | `{"killed":n}` |
| 1, 2, 3 | start a worker: `serve`, `serve --ahead`, `serve --shared-process` | `{"started":n,"pid":p,"file":f}` and its pipes, or `{"refused":n,"error":errno}`, with 0 for an error that has no number |
| 5 | on macOS: the pipes of this worker, which has ended, are closed. See "Large pipes" below | none |

Every other order has its answer, and that to an order to kill waits until the pipes of the worker have arrived. If an answer is
missing for 30 seconds, the service kills the starter. So the starter need not notice if Node does not confirm a pipe. Anything
else than these orders, such as the number of a worker that is there, ends it with a line that says why.

A starter that cannot lock itself says `{"unavailable":"…"}`, with what the system lacks, and ends without an answer to any
order. The service rejects the runs that wait with `ISOTAPE_SANDBOX_UNAVAILABLE`. On macOS the same is said if the checker does
not say that all is well.

**The checker**, only on macOS. The kernel ends a worker by SIGKILL when it does something forbidden. Whether this macOS
does so cannot be tried in a worker, which would be gone. So the starter runs `isotape-worker check` once, beside the
first worker, as `isotape-worker check --rules` and with the same rules on descriptor 0, and gives the service nothing
of that worker, not even its number, before the checker has ended with `yes` on its descriptor 1. Anything else that it
says there is the reason why no worker is used. If it says nothing, ends in another way or is not done after 15 seconds,
the starter says that it could not be shown that the sandbox works. All workers end then, and the starter.

`no room` is a word of its own: the system lets this user have no more processes or threads now, which says nothing about the sandbox. Then, and if there
was no room for the checker itself, the starter ends that first worker, and refuses the order as it does if there is no room for a
worker. With the next order it runs the checker again.

- The checker starts three processes at once, `isotape-worker check <act>`, and hands the rules on to each. Each locks
  itself as a worker does and makes one forbidden call: a system call (`call`), a call to the kernel's Mach part
  (`mach-call`), a routine called by message (`routine`). There is a list of what is allowed for each of the three, and
  none of these calls has a rule of its own. So each shows that the kernel goes by one list.
- Such a process writes `1` when it is locked, or `0` and the reason if that fails. If it is still there after the call it writes `2`
  (refused), `3` (went through) or `4` (failed for another reason). Only `1` and an end by SIGKILL is right.
- macOS writes a crash report about a process that ends so, unless somebody answers the kernel's question about it. The
  checker does that, and lets the three keep the one port the question goes by. A worker gives that port up, so for a worker that was ended macOS writes one, unless many processes crash at the same time.
- The three end by SIGALRM after 10 seconds, and the checker after 12, if something hangs.

**Answers** go out on descriptor 3, a socket that Node's `child_process` makes and reads (`stdio: 'ipc'`): JSON, a line
each. The pipes of a worker, for its descriptors 0, 1 and 2, are pairs of connected sockets. The starter sends the
service's end of each with a line `{"cmd":"NODE_HANDLE","type":"net.Socket","msg":{"of":n,"pipe":"stdin"}}`, the way one
Node hands a socket to another. Node confirms each, and only then the starter closes its copy. These names are Node's
own and are written down nowhere: another answer than the two it knows ends the starter loudly. If Node could not take
one, for want of descriptors, the worker is killed; also if the system refuses to send one, because the processes of the
user have too many on the way. The service sees that a pipe is missing. On macOS Node closes the whole socket if it has no descriptor left, and the starter ends,
with all workers. So the service opens a file there for each of the three pipes before a start, to keep their place, and
tries whether it could open 8 more. It closes one when a pipe has come, and the rest if none comes any more.

**A start that the system has no room for** (`EAGAIN`: this user or container may have no more processes and threads) is not
refused at once. A worker that a program has taken over may have used up all there may be. So the starter looks at the workers (see
"Threads" below) in that moment, while it has them. It tries again after each look that follows, and says `refused` when 8 of these have
not helped, which is after one to two seconds. Orders to start that come meanwhile wait behind it, and each has 8 looks of its own. An order to kill one that waits is answered
at once, with `refused` and `killed`. If there is no worker at all nobody can be found, and the start is refused at once.

`{"ended":n,"code":c,"signal":s}` follows by itself when a worker has ended, after its pipes have arrived. It has
`"memory":bytes` too if the starter killed the worker for having that much, `"threads":n` if it was for these, or `"headless":n` if its first thread had ended and others went on, and on Linux `"unasked":true` if the worker was
killed (SIGKILL) and not by the starter. The system does that when no memory is left, and the reason for the runs says so. An
order to kill comes also when the service sees that a pipe of a worker has closed. So the starter looks before it kills
whether the worker was killed already, and does not take that for its own doing: `ShdPnd` in `/proc/<pid>/status` has the bit of
SIGKILL from the moment on in which it is sent to the process until that is waited for. It has not if the signal went to one thread
alone, as by `tgkill` or for broken memory, which ends the process too: then the reason may be wrong. With `"filled":bytes` beside
it the worker wanted more than its own group may have (**Groups**, below), which is so much: `memory.events.local` counts an `oom`. That the first thread has ended
says nothing of this. A program that has taken over the worker can end that one and go on.

`{"gap":"end-first","why":"…"}` says that the first of the two bounds for memory below cannot be, and why, and `"look"` in its place the
same of the second. `"service"`: the kernel may end the service before a worker. `"limit"`: the starter cannot see the limit of its
group, or it is one of cgroups v1, and goes by the machine. `"groups"`: it can make no groups, and `"group"`: a worker got none of its own, and `"unlimited"`: the groups are there and no limit counts for them any more, all three only with `--groups`.
Two more gaps with that option report the reserve. `"reserve"` gives the requested and active amounts if they differ.
`"floor"` means that the reserve leaves less than 8 MiB for all workers. On macOS `"groups"` always comes then.
`"priority"`: the system lets no thread change its nice value, so the programs of all workers have [the same turn on a
processor](api.md#who-has-the-processor-first) as the service, see [Which threads give way](#which-threads-give-way).
`"gvisor"`: the name of the system says that it is gVisor, which accepts some of what isotape asks and does not do it. It comes before the first worker. [What is
missing there](api.md#inside-gvisor).
They can come at any time, and each at most once from one starter, which tries again all the same, but for `"priority"`. Workers run on, and the service emits a warning.
Only on Linux: if macOS does not say what a worker has, the starter ends with an error, and its workers with it.

`{"total":bytes}` comes once before the first worker, on Linux: the memory of the machine, or the smallest limit of the groups
the starter is in. The service bounds [the files](#the-file) by it. It is left out if the starter cannot look or says
`"limit"`, and then the service puts nothing into files.

**Memory on Linux.** Two things, because each has gaps that the other covers:

- *The kernel ends workers first.* It ends some process when no memory is left, and adds `oom_score_adj` to what each has, in
  thousandths of all memory there is: with 1000 a worker comes before every process that has 0 or less, whatever that holds, and the largest
  worker before the others. A service with a number above 0 comes first if it has more than the worker by `1000 - number` thousandths, so the
  starter tells the service of one above 500 (`service`). A worker cannot write that
  itself, because the filter of the starter, which it inherits, refuses to open a file for writing. So the starter opens its own
  `/proc/self/oom_score_adj` before it locks itself, writes 1000 there before each start, and what it had before when the worker
  is a program. The worker inherits the number. To change it takes a file opened for writing, which its lock refuses. While a
  start lasts the starter has 1000 too. All workers end with it if the kernel picks it then, but it does only if no worker is larger. Starts
  come one after the other. If the second write fails the starter keeps 1000 until a next start, and says `end-first`. The
  number helps also against memory that no number of a process shows, and that the kernel counts for nobody when it chooses: in a container
  with 256 MiB a child filled a file in memory that it did not map. Without 1000 the kernel ended the parent, with it the child.
  It is no guarantee for the service: the kernel can choose again before the memory of the worker is free, and may pass over
  the one that is ending. With groups this can still happen if the service exceeds its reserve or
  other programs fill the machine. See **Groups**.
- *The starter schedules the next look* 125 to 250 ms after the last one while there are workers. A slow worker start
  can delay it. How long to wait is left to chance, or a worker
  that a program has taken over could have little whenever it looks. It reads `/proc/<pid>/status`, one file for each. If the first thread
  of a worker has ended, that file says nothing of memory, and the starter ends the worker. An honest one ends with its first thread,
  so a program has taken this one over. Else it adds `RssAnon`,
  `VmSwap` and `VmPTE`, and kills a worker with more than half of `MemTotal`, or of the smallest `memory.max` of the groups it
  is in (cgroups v2, read once at its beginning). Only while memory is short: `MemAvailable`, or what a group has left without the files
  it keeps at hand, is less than an eighth. It asks for that only if it has found one with so much. This helps where the kernel ends a
  whole container (`memory.oom.group`) or first moves everything to swap. `VmPTE` counts because one byte read in each 2 MiB fills the
  tables and no other number. The file by which a worker gets long bytes does not count for it either, and is bounded by the service. While the service stands still and has not read what the starter said about many starts, the starter
  waits for it and does not look, as on macOS. `RssShmem` does not count: 8 runs that read the same 64 MiB of shared bytes have 512 MiB there.
  gVisor has neither `RssAnon` nor `VmPTE`. Only there, and only if the first is missing, `VmRSS` and `VmSwap` count, which shared bytes are in.

A limit set ahead does not do: a worker has 74 GiB of addresses before its first run, so `RLIMIT_AS` would bound
nothing, and `RLIMIT_DATA` counts neither shared memory nor what was made inaccessible.

**Memory on macOS.** The starter asks the system as often as on Linux what each one holds
(`proc_pid_rusage`, one call for each). It kills one with more than half of the machine's memory, but only while the
system is short of memory: `kern.memorystatus_vm_pressure_level` is not 1. It asks for that level only if it has found
one with so much. Much alone is no reason, because both numbers below count a page once for each place it is mapped at:
with 64 MiB of shared bytes that 1, 4 and 12 runs only read, a worker seems to have 143, 337 and 858 MiB. On GitHub's
Macs with 14 GiB the level rose when one process really held 6.75 to 7.75 GiB. Of `ri_phys_footprint` and `ri_resident_size`
the larger one counts: a process can take pages out of the first and go on using them (`MADV_FREE_REUSABLE`), and the
second has no compressed ones. So one that has much of both kinds can hold up to twice what counts, by the kernel's
source; the sum of the two would count most pages twice. Neither has a page that the process holds and cannot reach at
the moment: one it made inaccessible (`mprotect`), mapped again and did not touch, or sent to itself in a Mach message.
All of them come back whole, so code that has broken out of V8 can hide memory in this way (#101). While the service
stands still and has not read what the starter said about many starts, the starter waits for it and does not look.
The kernel there refuses a limit set ahead (`setrlimit` with `EINVAL`), because a process maps far more than it uses.

**Threads.** At the same look the starter kills a worker with more threads than `128 + 4 × <runs>`, and counts at most 64 runs. A worker cannot be kept from starting
threads, and all processes and threads of the user, or of the container, count toward one number. When that is reached
no worker of anybody starts. We count at most 87 in an honest worker beside its runs: 16 of V8, the first one, 6 of isotape, and 64 on which the isolate of a run
that is over is still taken down, because the heap of a process has a place for so many. Each run needs one more. Threads for runs
wait for the next one and do not end. The rest is there so that no honest worker comes near the bound. The service says
`maxRuns` for `<runs>`, or with a process for each tenant `maxRunsPerTenant`, if that is less, and never more than 64: so many have room in the
heap of a process. On Linux the number stands in the file
that is read for the memory. On macOS it takes one more call for each worker (`proc_pidinfo`). What stays open: between two looks a
worker can make as many as the system lets it, and then a start waits, as above, and a thread that another worker needs is
refused, which ends that worker. With a group of its own a worker gets 16 more at most, so that the look still finds it.

**Groups.** With `--groups <keepForServiceMiB>`, on Linux, each worker gets a group (cgroup v2) of its own with `memory` and `pids`, where the group of the service
may be divided:

```text
the group of the service, such as a systemd unit or a container
├── isotape-service        the service, and all others that were in the group
└── isotape-workers        memory.max = max(8 MiB, outer size − service reserve)
    ├── common             workers that got none of their own
    └── <keeper>-<number>  one worker: memory.max, pids.max. The keeper by its number and when it began
```

- *Who may.* The starter lays this out before it locks itself. It holds the folder (`flock`) meanwhile, and one that finds all
  of it there goes on with it. The group has to be the service's to divide: marked with `user.delegate`, as systemd from version 251 on and
  Docker do it; or the top of what a container sees; or owned by the user, if that is not root and it is not below a user's own systemd, because an
  older systemd marks nothing. If the group above is marked and the own one is not, that is `DelegateSubgroup=`: the service stays where
  it is. And nobody else may use it: each process in it is the service, or above or below it, there are no groups in it but
  `.control` of systemd, and it hands down nothing else than these two. Else nothing is changed, and `groups` says why. What fails
  halfway is taken back; if only the keeper cannot start, the two groups stay.
- *One reserve per layout.* Under the setup lock the starter asks for conflicting locks on
  `isotape-workers/memory.current` with `F_GETLK`. Each starter holds a shared POSIX record lock one byte
  long at an offset equal to the reserve in MiB. The first chooses the offset and later starters use it,
  reporting `reserve` if they asked for another. `F_SETLK` sets the lock without writing data. The starter keeps
  exactly one descriptor for this file. Closing any descriptor for the same file releases this process's locks.
  Children do not inherit them. After the last starter exits a new one can choose a different reserve.
- *Which limits count.* At each look the starter checks whether the machine has no swap or a group around the
  service has `memory.swap.max` of 0 and a finite `memory.max` there or further in. If neither applies, existing
  groups stay but `memory.max` of all workers and of each one becomes `max`. Otherwise the size is the smallest
  of `MemTotal` and every visible enclosing `memory.max`, even further out where other programs can use swap.
  Swap never adds RAM. The starter checks `SwapTotal` and, if needed, the swap limits from the outside in up to
  the first zero. zram counts as swap, as does an unreadable swap setting.
- *Not beside swap.* If no limit counts when the starter begins it makes no groups. Whether the machine has swap is `totalswap` of `sysinfo` there (`/proc/meminfo` may be made up in
  a container); if it had some then, the machine never counts later. `groups` names all that is missing at once: the right to divide, the ban on swap, and the memory limit
  if the group with that ban or a further one inwards has none. Nothing is changed for that. If another starter has laid out the groups and a process is in one of them, this
  one joins them all the same: beside them its workers would count as the service. If nobody is there it only renews, once, the limits that `isotape-service` has a copy of.
- *The keeper.* The lock of the starter refuses to make a folder, to open a file for writing, and `clone3`, so to start a worker in a group.
  None of that is loosened. The starter forks a small process before, `isotape-groups`, with a lock of its own: a filter that ends it for all but its few calls, on
  one folder and one socket, and Landlock, which keeps its paths in that folder. Without Landlock (before Linux 5.13, or turned off) only its own care does: it makes
  them from numbers. It reads two words of 5 bytes from the starter, "make
  one" and "remove number n", and removes only what it has made. It answers with a number and two descriptors: `cgroup.procs` and
  `memory.max` of the group, both for writing. One group is always made ahead, so a start does not wait for it.
- *Entering.* To move a process, the kernel waits until each processor has done something else (an RCU grace period), 4 to 15 ms, and
  `clone3`, which starts one inside, is refused by this lock and by Docker's. So one process is always ahead, `isotape-next`, a copy of the
  starter without what that has open for others: it writes `0` to `cgroup.procs`, waits for one byte with the pipes and the file, and becomes the worker. So all that a worker ever has counts
  in its group. The descriptors close where a program starts, and a worker can open none for writing. If somebody has ended the one ahead, such as the
  kernel when all workers together were full, the starter makes another one, and that start waits. So does one that comes right after another.
  If that one fails too, or does not answer within two seconds, the worker starts in `common` and `group` says so. If it cannot get in there either, it is refused: it
  never starts beside the service.
- *All workers.* At each look, after each start and after a worker ends, the starter subtracts the agreed reserve
  from the outer size. It uses a minimum of 8 MiB for the waiting process and reports `floor` if it must use more
  than the difference. Even one worker can need more. Service memory, open files and cache use do not enter this
  calculation. The service can still exceed its reserve.
- *One worker.* Start with the larger of half the outer size and the combined budget less an eighth of the
  outer size and less what other workers have. Leave a gap between this worker plus the others and the
  combined limit, one thirty-second of the outer size clamped to 16 through 256 MiB. If the gap would leave
  less than half the remaining room for this worker, allow half instead. Always allow what it already has.
  A small worker (no larger than the gap) gets its limit rounded down in steps of a sixteenth of the gap.
- *Worker usage.* Subtract reclaimable cached files from `memory.current` using `memory.stat`. Shared memory,
  file names and memory given back with `MADV_FREE` then written again count as taken. When more than twice
  the gap remains, a small worker needs only one read. Any part of that reading that might be files counts
  against its room to grow. The workers' group includes workers of other starters and those in `common`.
- *Changing limits.* Limits fall for individual workers first and rise for all first. If the workers already
  have more than a reduced budget, the starter ends the worker whose group has most and reports `memory`.
  In `common` it compares processes. Linux can drop a process from `cgroup.procs` before returning its
  memory. If `pids.current` counts more threads than the starter can account for, the first worker
  inspection that sees the difference sets aside one inspection interval for memory to return.
  The interval stays fixed even if a start finds no room and the starter looks again immediately.
  The first worker inspection at or after the end of that interval can act on a continuing excess,
  whether scheduled or prompted by a start without room. Recalculating limits on a start or exit
  alone can neither begin nor end the wait while the difference persists.
  If the worker that was largest at the first inspection disappears from the comparison while
  the counts still differ, the starter allows one more interval for its memory to return.
  A change of rank alone does not extend the wait. Each decision uses the current largest worker.
  A process waiting to be reaped can count long after it gave back its memory, so there is no
  further extension. Slow or overlapping exits can still cost another worker its run.
  The starter waits for memory to return before lowering the combined limit, so
  Linux need not end another worker for that same excess. Each starter acts only on its own workers, checks
  the excess again before ending one, and limits new workers while waiting. A sudden reduction can fill the
  outer group before the next look. Before Linux 6.16 the kernel can reclaim memory during the write itself.
- *The other limits.* `pids.max` is 16 more than the starter allows. `memory.oom.group` stays 0,
  and that of the container does not count for a limit further in.
- *The end.* The keeper removes a group when the starter says that its worker has ended, and all when the starter is gone, which waits for it half a second at most and then ends it. If it is gone itself, new workers
  start in `common`, `group` says so, and the next starter removes what is left. `isotape-service` and `isotape-workers` stay.
- *What it costs.* Agreement takes two `fcntl` calls once per starter. Each normal look reads `/proc/meminfo`,
  one `memory.max` per enclosing group that has it, swap limits as above, two usage files for all workers and
  one or two per worker. It writes one combined limit and each changed individual limit. For a worker with
  at most 8 MiB whose limit changes it checks whether the group is empty. It also copies the outer
  `memory.max` and `memory.high` into `isotape-service` when they change, for programs that look only there.
  These files stay open. Only when choosing a worker in `common` over budget does the starter also
  read `pids.current` once. It already reads each process's thread count from `/proc/<pid>/status`.
  While waiting it looks up one saved worker number in its table and checks for that process
  as it compares the workers. It makes no extra pass and sets no separate timer.
  With no worker it checks every two seconds. The keeper still makes a group ahead
  and removes it after the worker ends. The waiting process costs one more group and some 100 KiB of its own.

**Large pipes**, only on macOS. A pair of sockets there has room for 8 KiB each way, so an input of 32 MiB took more than 5000 writes,
and about one in five found no room and had to wait for the service's event loop to come round. It goes by the socket that is written to (`SO_SNDBUF`). So the starter
gives two sockets of a new worker room for 128 KiB before anything else has them: the service's end of the input, and the worker's end of the output.

- *What it costs.* What nobody has read yet lies in memory that the kernel has for all sockets of the machine, those of its network too. A
  worker that a program has taken over can keep all three of its pipes full, and the input in both directions. In the worst case we found,
  that memory is about five times the bytes: 1.4 MB for a worker with large pipes, and 150 KB for one with 8 KiB. It cannot raise the room: its
  sandbox ends it for the call.
- *The bound.* So not every worker gets it, only as many at a time as can hold an eighth of that memory together in their large pipes in the worst case, going by
  its blocks of 2 KiB and `kern.ipc.nmbclusters`: 10 on a Mac with 8 GB, 21 with 16, 42 with 32 or more. The others keep 8 KiB, and are only
  slower. With the default options and all workers hostile, all pipes of one `Isotape` together hold at most 31 % of these blocks on a Mac with
  8 GB or more, also while setups run, and 37 % on a machine with 7 GB. With 8 KiB for all it was up to 19 and 26 %.
- *Several add up.* The eighth is for each `Isotape`, because each has a starter of its own. With 8 GB or more two can hold up to 61 %
  of the blocks, three up to 91 %, and four all of them. With 7 GB two can hold 74 %, and three all. If all are used up, other connections of the
  machine find no room either. So have few `Isotape` on a small Mac, best one for all tenants.
- *Calculated and measured.* These shares are calculated. Measured is one `Isotape` on a machine with 7 GB and 129 workers, all pipes full: 36 %, and new
  connections still worked.
- *What is not counted.* A worker that a program has taken over can [outlive a starter that was killed](api.md#life-cycle), and what it holds then comes on top.
- *If the system does not say* how much there is, nobody gets large pipes.
- *Who gets it.* The first ones, and no place moves to another worker. A place is free again when the process has ended and the service
  has closed its ends of the pipes, which it says with order 5: until then what the worker wrote can still lie there. An order 5 for a worker
  that has not ended ends the starter.
- *If the system gives less* than 128 KiB, or refuses, the worker works with what there is. Nobody is told, because nothing is weaker, only slower: `sysctl
  kern.ipc.maxsockbuf` says what the most is.

**Open files.** On Linux a worker may have 16,384 files open at most, or as many as the service if that is less (`RLIMIT_NOFILE`, set before
the worker is a program, so it cannot raise it). It would inherit the number of the service otherwise, which can be a million, and the kernel has
about 2 KiB for each that count for no process. An honest worker has its three pipes and one file for each handle to shared bytes. macOS keeps the inherited number.

**Killing** cannot hit a stranger. The starter is the parent, and the system gives the id of a child to nobody else before the
parent has asked how it ended. After that an order to kill it does nothing.

`f` is `true` if the worker has the file. If the starter cannot open it, the worker starts without, and `f` is `false`.

**Descriptors.** A worker inherits its own three pipes, its file and nothing else: all others close by themselves where a
program starts. After the start only the service and the worker have them.

**Ends.** All workers end with the starter, and it ends with the service:

- The service ends in any way: the orders end, and the starter kills all workers and exits.
- The starter ends in any way: on Linux the system kills each worker (`PR_SET_PDEATHSIG`, set before the worker is a program,
  and again by itself). On macOS nothing does: the service closes the input of each worker, which ends it, and its other
  pipes a second later, because a worker that a program has taken over need not end. The service lets what they had said
  arrive and gives up their runs. The next start brings a new starter.

**What is refused to it**, and to what it starts. On Linux a filter on system calls answers these with an error:

- the calls that make or connect a socket, but for pairs connected to each other, and of those none for datagrams;
- those for an io_uring: through its memory the system would take orders for what is refused here;
- opening a file for writing, and the calls that make, change, move or remove one by its name;
- the calls that trace another process, read or write its memory, take its descriptors or change its limits, and those that
  send it a signal, but for SIGKILL and SIGABRT;
- the calls for shared memory, semaphores and message queues with a key, and for message queues with a name;
- the calls for the keys that the kernel keeps for a user, and `userfaultfd`, by which a process stops another one, or
  the kernel, in the middle of reading its memory;
- the calls for mounting, other namespaces and other users;
- those by which root loads code into the kernel or starts another one, restarts the machine, or changes its clock, its
  name, its log, swap, accounting, quotas and access to devices by port.

Shared memory and semaphores with a name are files under `/dev/shm`: it can open one that is there for reading, as any
other file, and make or change none.

This is a promise about these calls and not about what else leads to the same: a list of what is refused cannot give that.
Known to stay open: it can start programs and read files, because the start of a worker is just that. Files show other
processes of the same user too, with their environment and, where the system allows it, their memory: also those of the
service, and the secrets in them. Through `ioctl` it can have the system send others a signal about a descriptor. And it
can change how much processor time they get.

It has no descriptors but its orders, its answers, `/dev/null`, descriptor 2, two of its own for noticing the end
of a worker, and the file of a worker while it starts that one. Its environment is erased, it leaves no core dump, and others cannot read its memory. `isotape-sandbox` has both lists.

So a worker starts with more rights than a guest may have. It puts on the stricter lock of its own before it reads one
byte from the service, and says `hello` only after that. If the lock fails, it says `unavailable` instead, and ends
with everything unread.

**On macOS** the starter refuses itself nothing of this list. What a process starts there inherits its sandbox, and a
sandbox cannot be put on twice: its workers could not put on theirs. Only the environment is erased, and there is no
core dump. It also stays the only one that can end a worker that was taken over.

## The file

A pipe is slow for long bytes: the system copies them in and out again, 64 KiB at a time, and the service has to come
back for each piece. So on Linux each worker has a file in memory beside its pipes. The service writes a `Uint8Array` of
64 KiB or more there once, and the message has its place instead of its bytes: tag 13 of the [values](#values). The worker
copies it out of the file into the memory of the program.

**Whose it is.** The service makes one file for each worker, before it starts the worker, in `/dev/shm` with `O_TMPFILE`
and `O_EXCL`: it never has a name and can never get one. It belongs to that one worker until that ends, and never to another. The
starter opens it anew through `/proc/<service>/fd/<number>`, for reading only, and refuses what is not a file or has a
name. The worker gets that as descriptor 3, maps 256 MiB of it for reading, however long it is, and closes the descriptor
before it locks itself.

**Who can write to it** while the worker has it: the service, and other processes of the same user or of root outside of
isotape's sandboxes. These can open it through `/proc/<service>/fd`, as the starter does, but for writing too. With the
usual setting of Ubuntu (`ptrace_scope` 1) they can do that even where the system does not let them change the memory of the service. The
starter and the worker cannot write to it, and neither can a program that has taken the worker over: they may not open any file for writing. The system does not let a file
be written, made shorter or mapped for writing by a descriptor that only reads, nor such a mapping be made writable. So a
program never finds its input changed by another program, or anything that one wrote.

**Who can read it:** those other processes too, and the worker, all of it, for as long as it lives. For a program that has taken its worker over that
includes the bytes of earlier runs in the same worker. With a process for each tenant those are the runs of its own tenant; with
`--shared-process` they are those of all tenants, whose runs share the memory of the process too.

**Places.** Each array has a place of its own, from the start of a page of 4096 bytes. The service

- writes the bytes first and sends the message after that;
- keeps the place until no thread of the worker reads there any more: until the `ended` of the run has arrived and, if that has the flag `2`, its `back` too; or the worker is gone, or the run was taken back before any of it was sent. Only then it writes others there;
- never makes the file shorter while the worker lives: the system ends a process that reads behind the end of a file;
- writes all long bytes of a message there or none, and makes the file longer only if there is room for all;
- overwrites nothing for secrecy. The bytes of a run stay until those of a later run of the worker are written over them, or the worker ends;
- closes the file when the worker has ended and its pipes are read to the end. Until then its last words can hand a run back, whose
  input the service reads from there. Then the system frees the memory, and the next worker may have the room.

So the service never writes to a place while a thread reads it, and the worker copies it like any other memory. The other
processes that could write there are trusted not to. A thread that is lost never says `back`, and its places are kept until
the process is gone: about 15 seconds after the `ended`, or 17 if a program owns the process, see "Leaving".

**How large.** All files of a service together have at most 256 MiB, at most half of `/dev/shm`, and at most an eighth of the memory
there is: the kernel counts their pages for the group of whoever writes them first, which is the service, and so toward the limit of
its container. A file grows by at most half of what is free there. The answers to the calls of one run take at most 64 MiB. A thread of Node counts as a service of its own. What
finds no room goes in the message, by the pipe, as do all bytes on macOS and wherever there is no file: that is slower,
and the program cannot tell. Containers of Docker have 64 MiB in `/dev/shm` unless told otherwise, so 32 MiB for this.

**When it is not known yet** whether a worker has its file, the service goes by the last one that was started. If that
turns out wrong and it has sent places, it ends the worker with a line that says so. Before the first one is up it
uses the pipe.

## Values

One tag byte, then the content. The kinds are the table "Values" in [api.md](api.md#values).

| Tag | Value | Content |
|---|---|---|
| 0 1 2 3 | `undefined` `null` `false` `true` | |
| 4 | whole number from −2³¹ to 2³¹−1, not `-0` | varint of `(n << 1) ^ (n >> 31)`: 0, −1, 1, −2 … are 0, 1, 2, 3 … |
| 5 | any other number | IEEE double, 8 bytes |
| 6 | bigint | varint `words × 2 + negative`, then the magnitude in 8-byte words, lowest first. At most 2²⁴ words |
| 7 | string | string, see below |
| 8 | `Date` | double: whole milliseconds within ±8.64 × 10¹⁵, not `-0`, or NaN |
| 9 | `Uint8Array` | varint length, the bytes. If there are 65,536 or more, 0 to 7 bytes 0 come before them, up to an offset in the body that is a multiple of 8 |
| 10 | array | varint count, the elements |
| 11 | object | varint count, then for each entry the key (a string without tag, at most 16,383 units) and the value |
| 12 | shared bytes | varint id. Only to the worker |
| 13 | `Uint8Array` in [the file](#the-file) | `u32` where it begins there, a multiple of 8; `u32` length, 65,536 or more; then bytes 0, up to an offset in the body that has the same remainder by 8 as the length. Only to a worker with a file |
| 14 | [the longest bytes](#the-longest-bytes) | `u32` where their content begins in the body, a multiple of 8; `u32` length, 65,536 or more; then the value. Both 0: there are none. Only to the service, and only in front of the whole value |

A **string** is a varint `units × 2 + wide`. Not wide: one byte a unit, Latin-1. Wide: if this offset in
the body is odd, one byte 0; then UTF-16, two bytes a unit. At most 2²⁹−24 units, V8's own limit.

What readers check, in both languages with the same error name:

- **Counts.** Every element takes at least one byte and every entry two. A count is accepted only if
  that many fit into the rest of the body beside what the arrays and objects around it still need. So
  all counts of a message together never pass its length, and a reader may make room for each at once.
- **Depth.** At most 100 arrays and objects one inside the other; the writers refuse the 101st too.
- **One reading.** `-0n`, a bigint with a zero word on top, a fractional or out-of-range date, padding
  that is not 0, and bytes after the end are errors. NaN is always the one NaN: V8 gives some bit
  patterns of it a meaning of their own.
- **Long keys.** V8 hashes a name longer than 16,383 units by its length alone and compares it with every
  other of that length in the service, also those of earlier messages and other programs. No charge on one
  message bounds that, so such a key is an error. The writers refuse one too.
- **Keys.** `__proto__` and other names of `Object.prototype` are defined as own properties, never
  assigned. A key that comes twice has its last value at its first place, as in `JSON.parse`.

### The longest bytes

The service gets a message in pieces of 64 KiB, and has to put them somewhere before it can read the value. So the worker
says in front where the longest `Uint8Array` in the value is, if one has 65,536 bytes or more. The service
puts those into an `ArrayBuffer` of their own while they arrive, and that is what your code gets: they are copied
once, a piece at a time, and not a second time as a whole.

- The worker says it in front of every array, every object and every such `Uint8Array`, with zeros if there are no long
  bytes. In front of other values it says nothing. The service refuses a value where it is missing, and one where it should not be:
  with `bad-field`, or with the name of whatever does not fit first.
- Among several, the first of the longest. The others are copied out of the message, as short ones are.
- **It is said by the hostile side.** Memory is made only for a place inside the `total` that was allowed, and the place of
  the bytes in the message is not made then: both together have at most 7 bytes more than the message. When the value is read, a `Uint8Array`
  of this length must begin at this place, or the message is refused: with `bad-field`, or with the name of whatever does not
  fit first, for what is left of the message is read without the bytes that were taken out.
- If the pipe cuts the message within its first bytes, before the length, the service takes the message as a whole and copies the bytes out of it.

### Size

A few bytes can become a large object: `09 00` is an empty `Uint8Array`, about 200 bytes of heap. So
`valueBytes` limits not the encoding but the **size**, a fixed estimate of what the value takes in the
service:

| | Charge | On top |
|---|---|---|
| `Uint8Array` | 256 | its bytes |
| any other object, array, `Date` | 160 | |
| each key of an object | 128 | its text |
| anything else | 40 | a string's text; a bigint's words, 8 bytes each |

Text counts as it is sent: 1 byte a unit, or 2 if wide.

- The worker counts while it writes and stops at the limit. **The service counts again while it reads and
  stops before it makes what would pass the limit**, since a broken worker need not have counted. Both
  get the same number; the vectors hold it.
- **No kind takes more bytes in the message than its charge.** So a body is never longer than its value
  is large, and `valueBytes` also bounds the frame's `total`.
- An object with an array index as a key is made to keep a table for such keys. Otherwise V8 makes
  room for every index below, and a lone key `"1000"` takes 12 KiB.
- `valueBytes` is at most 1 GiB. Past 2²³ names in one object V8 is slower by orders of magnitude for each
  further one; by the charges, no value within 1 GiB has so many. The service allows no larger limit.
- Many names with one hash would be slow too, and only Node's secret hash seed keeps a guest from finding
  them. The service needs Node 24.14.1 or newer, in the 25 line 25.8.2, and the client refuses any
  other. In 24.0.0 to 24.4.0 the seed does not protect ordinary names (CVE-2025-27209). In 24 before
  24.14.1 and 25 before 25.8.2 it does not protect strings that look like array indexes
  (CVE-2026-21717). As keys the latter did not slow the reader in any version measured, 22.22.1 to
  26.15.1, since V8 keeps them as numbers. Elsewhere in the service they may.
- The size is what the value takes once it is there. While a bigint of more than one word is read, a copy
  of its words exists beside it. Those under 8 KiB are copied into 16 KiB that each thread keeps, a longer one has a
  copy of its own for that moment.

`node --expose-gc packages/isotape/test/protocol/memory.ts` compares the charges with the real heap for
the worst shapes known. Run it after a change of the charges or the reader, and for a new Node version.

Why like this:

- **Not V8's serializer.** Node 24 writes its format version 15 and refuses 16, which the worker's
  V8 15.8 writes. Its reader is also not meant for hostile bytes.
- **Not JSON.** It has no bigint, bytes, `Date`, `undefined`, NaN or `-0`.
- **Latin-1 or UTF-16, not UTF-8**, because these are the two forms V8 holds strings in. Nothing is
  converted, and lone surrogates survive.
- **The padding byte** puts UTF-16 where a 2-byte read is aligned. V8 and Node take it from there
  without a copy in between when the body itself starts at an even address.
- **Long bytes at a multiple of 8.** There an `ArrayBuffer` can lie in the message itself: a program may see it as
  numbers of 8 bytes, and `Atomics` needs them aligned. Shorter ones are cheap to copy, and
  small messages do not grow.
- **The bytes 0 of tag 13** make what follows stand as if the bytes were in the message: a string of UTF-16 needs its
  byte 0 in both or in neither. So the service writes a message once, before it knows whether there will be room in the file.
- **Count in front**, not an end mark: V8 knows it before the first element.

## Copies

| | Writing | Reading |
|---|---|---|
| Service | value → message, once, and growth. Cutting copies nothing. Long bytes: value → [file](#the-file), once, or → message, once, without growth | none when a whole message arrives in one chunk, else one, into a buffer of the final size. Then message → objects, once, but for [the longest bytes](#the-longest-bytes): pipe → where they stay, once |
| Worker | V8's heap → message, once, and growth. Cutting copies nothing | pipe → body; growth, when the body is over 128 MiB. Then body → V8's heap, once, but for long bytes and shared bytes: below. Long bytes in the file: file → the program's memory, once |

On top of that:

- **Growth.** A buffer that is too small is replaced by one twice as large, and what is in it copied: less
  than twice the message's length in all. What costs is less the copy than the new memory it goes to, which the
  system hands out page by page. In the service it starts with 64 KiB; in the worker the core can
  give one that has room. In the service a small message is copied once more when it begins in a slab and
  does not fit into the rest of it.
- **Room for 4 MiB or more in a message to the service:** the worker asks Linux for pages of 2 MiB, for the reason given for
  long bytes in the file below. That is one system call more, each time such room is made. A system that refuses gives small pages.
- **The worker reads the pipe through a buffer of 16 KiB.** What it asks of the pipe in smaller pieces is
  copied once more out of it: a small message as a whole, and up to 16 KiB at each end of a full frame.
- **Long bytes that come in the message stay there.** A `Uint8Array` of 64 KiB or more is given to the program where it lies, if the rest
  of the message is at most a sixteenth of it, and is the program's to write to. The whole message stays in memory as
  long as the array does; without that condition a program could keep far more than `buffersMiB` counts for it. If
  the condition does not hold, it is copied like any other. For the room in the limit V8 is asked for a buffer of the
  same length, which goes back at once and is never written to: so V8 collects garbage and refuses as for a copy.
  If that is a large buffer, its place among the [1,024 a program can have](memory.md#how-are-buffers-counted) stays
  with the array until the array goes.
- **Long bytes in the file** are copied straight into the memory of the array. V8 makes that as for any array of the program,
  but without zeros first. From 4 MiB on the worker asks the system for it in pages of 2 MiB: in pages of 4 KiB it takes
  longer to get than to fill.
- **A run that waits** for a process has its long bytes copied into its message when `run` returns, and they go to the file
  from there: one copy more. If a process hands a run back, they are read from the file of that one and written to that of the next: two more.
- **A call that has to wait** for `hostCalls` or `valueBytes` is copied twice more: as a message onto the
  program's heap, so that it counts toward its limit, and out of it when its turn comes.
- **A call that is held** to go out with others is copied once more, into the buffer they share, and so is an `ended`
  that goes along. Both only up to 4096 bytes.
- **An answer that waits in the service** is copied once more if the buffer it was written into is more than an eighth
  longer: a small one, which shares its buffer with others, and a large one whose buffer grew beyond it.
- **A state**, in the setup's process: V8's own bytes → one buffer with the 48 bytes in front → `ended`. The service
  keeps the body it read and writes from it to each process. In the worker the body it read is the state: ordinary
  memory that nobody writes to, cut to its length if it grew beyond, which can copy it once more. V8 reads it anew
  for each isolate.
- **Shared bytes** are copied by the service when it is given them, and written to each process from that copy. The
  worker takes them a frame at a time: pipe → room for one frame → where they stay, on Linux an anonymous file that
  is then sealed. So they are never in its memory twice as a whole. A run maps them, once for each of them, and
  copies nothing but the pages its program writes to.
- **Output** is collected in a buffer of the run, outside the program's heap, and copied from there into
  `ended`.
- **Bigints** go through a copy of their words: in the worker both ways, in the service when read, and as
  hexadecimal text when the service writes one.
- **Zeros.** The worker fills the place of a string or of bytes with zeros before V8 writes there. A known gap:
  the core may close it.

A small message costs the service no buffer of its own: messages are written into 64 KiB slabs that
all processes share. Only `cancel` and `release` have one, of 12 bytes: nothing counts how many `release` wait, and
each would keep a slab. A larger one gets its own, which the writer does not keep. In `isotape-protocol`,
writing a value, a `call` or an `ended` into a buffer with room allocates nothing. From about 16 KiB on,
room is 40 bytes more than the message needs: the writer looks for a head and for the end of an `ended` before it knows how long they are. If there is less,
the buffer usually doubles as any `Vec` does, but never past what the limit still allows. Reading a value allocates nothing either, except for bigints.
Reading `start` and `prepare` makes their lists.

A run without host calls is one message each way, a host call one each way. A `taken` comes each time the program was given 2 MiB of answers or more since the last, so at most one for each 2 MiB. A call whose run has ended gets no answer.
A tenant's first run of a text in a process adds one there, with nothing to wait for.

The worker sends the first `call` a program makes at once. It holds back those that follow until the program
waits, so that calls made together are two writes if they may all be in flight at once, are together below
64 KiB and find room in the pipe. The end of the run goes along with the calls that are still held if it has at most 4096 bytes, its
buffer at most 65,524, and all of them together with their headers at most 65,524. Else it goes alone, after them. If the program goes on
without waiting, a thread sends them after a millisecond, or two if it has just looked. A `call` of more than
4096 bytes is not held, since that costs a copy; it goes after what was held before it. Answers that the worker
reads together wake their program once, or twice if the program reads itself and one read of the pipe does not bring them
all. After that the reader reads for a while.

## Who reads the pipe in the worker

A thread of its own reads all messages, the *reader*. To wake the program's thread for an answer takes it a third of the
time of a small host call. So the program reads its answers itself while it waits, if it is the only run of its process.
A run counts until its `ended`, not until the `back` that may follow.
With `--shared-process` it never does.

One thread at a time has the *turn*. Only that one touches the pipe, its buffer of 16 KiB, and what the messages have
brought so far.

| Who has the turn | Meanwhile | It ends |
|---|---|---|
| the reader, as at the start | it waits in `read` | It has read answers, and one read of the pipe brought each of them whole. If one did not, the reader goes on until that was so 16 times in a row. Nothing else is in the buffer, no message has come in part, and there is one run, which goes on: then nobody has it. That is said under the lock of the run, in one step with handing over the answer. In all other cases the reader goes on |
| nobody | the program computes, and may wait again soon | The program waits: it has the turn, under the lock of its run too. Or the reader finds, after 250 µs, that the program has not waited meanwhile, or the run ends: the reader has it |
| the program | it waits in `poll` for the pipe and for the *bell*, a pipe of the process to itself. On Linux it [looks for a moment](#before-it-sleeps) before it sleeps there | see below |

When `poll` returns, the program reads the pipe once if something is there. If that is nothing but whole answers for its own
run, it takes them, by the same checks as the reader. Then nobody has the turn. But if something else is there, it has
the reader's turn come and wakes it: part of a message, any other message, the end of the pipe or an error. The bytes stay
in the buffer, so none is lost or read twice, and the reader gives the program the answers that came before them: it sees
first whether a `cancel` came along.

While the program waits, the reader looks after 250 µs, once or twice, and then sleeps until the program lets go. If that comes
without an answer, because a timer is due or the bell rang, the reader has the turn from then on, until it has given an answer
again. The answer may take long, and else each timer would wake the reader once more.

- **Who has other news for the program rings the bell**: a stop by any limit or by `cancel`, or that it is to collect its
  garbage. That is under the lock of the run, and the program said under the same lock that it goes to `poll`. When it is
  not there, it is woken as every waiting thread is.
- **A program with a timer that is due** does not wait, but looks once whether an answer is there. Such a look does not
  keep the reader away.
- **A program never has the turn while its JavaScript runs.** So a thread that is lost there does not keep it, and a
  message for others, such as a `cancel` or a `start`, lies in the pipe for half a millisecond at most, and what the system
  takes to run a thread: the reader may begin its 250 µs anew once, if the program has waited in the first ones.
- **Any other wait of the program is as without all this**: it sleeps, and the reader wakes it. So it is beside
  another run, for a while after answers that one read did not bring whole, when no call waits for an answer, and on
  macOS when a timer is due within a millisecond: `poll` cannot wait for less there. After such a wait the reader keeps
  the turn until the program has waited for longer.

Reading its answers counts toward the program's [`cpuMs`](api.md#limits).

### Before it sleeps

To wake a thread that sleeps takes a good part of a small host call. So on Linux a program that has the turn first looks for 50 µs, again
and again, whether something has come, and sleeps only then. A function that has its result at once mostly answers within that.

- **It looks with a `poll` that does not wait**, for the pipe and the bell alike, so a stop or a `cancel` is seen no later than in
  its sleep. Between two looks it offers the processor to other threads (`sched_yield`): with few processors that may be the
  service, which is to answer.
- **If nothing came within the 50 µs, it was in vain,** also if the answer is there right after: then others needed the
  processor. The next 16 waits begin with sleep, and twice as many each time that it was in vain again, up to 1024. An answer in
  time halves that number. So a slow function, or a machine with more to do than processors, costs a look now and then.
- **A timer that is due within the 50 µs** makes the program wait as before, and counts for nothing. Nor does the bell alone.
- The number belongs to the process, not to the run: many runs have only a few calls each.
- That time counts toward `cpuMs`: the program's thread is at work.
- **With one processor** for the service and its workers there is nothing to gain: calls took as long as before, or up to 8 % longer.
- **Not on macOS**: on virtual Macs of GitHub one call after another took 12 to 34 % longer with it.

## Which threads give way

On Linux each thread has a nice value of its own and takes it over from the thread that starts it. Without a right of its own it can raise it but
not lower it again. Those that work for programs have 5 more than the worker was started with, 19 at most:

| Threads | Nice value | Why |
|---|---|---|
| `isotape-run`: programs, `prepare`, compiled forms, isolates made ahead | 5 more | They are what the service should not wait for |
| V8's own (`V8 DefaultWorke`): they help to collect the garbage of programs, and compile nothing here | 5 more | A program makes the work for them, and its thread waits until it is done. With the service's value 30 programs with a million objects each took so many turns from the service that a request of 5 ms took 21 ms, and 15 with 5 more |
| the reader, `isotape-write`, `isotape-late` | the service's | All tenants of the process wait for them. If a program is alone in its process, [its own thread reads](#who-reads-the-pipe-in-the-worker) while it waits |
| `isotape-watch`, `isotape-pages`, `isotape-lost`, `isotape-leave` | the service's | They hold programs to their limits, so they must not wait behind them |
| the starter | the service's | It ends workers |

A thread for programs does this once, when it starts. It sets a number and adds none, so a second time would change nothing. V8's
own are lowered by the thread that has started V8, before the lock is on, which allows a thread no more than to change its own.
They could not inherit it from a thread that starts V8 and has given way: where the processor has keys for memory, V8 wants all threads
that use it to come from the one that has started it.

Before the first worker the starter tries the call in a child, because the rules that a service was started under may end whoever makes
it. If it is refused, the child ends for it, or `/proc` does not show the threads of this process by the numbers they have here, the service hears [`"priority"`](#the-starter), and all workers get `--same-turn`: they never make it.

## The seam to V8

`isotape-protocol` does not know V8. The core gives it two traits. `Source` tells the shape of a
handle, fills byte slices inside the message, and hands out elements and properties. `Sink` makes
handles from slices of the message. It asks for the parts of an array or object one by one, so that their
handles can go with it: they are memory of the program. The codec does the walking, depth, limits and the
place in a refusal. No tree is built in between. The tests implement both over a plain Rust enum.

## Testing

`cargo test` and `pnpm test` check the vectors, random values, and damaged bytes: a fixed number of
cases from a fixed seed. `tests/differential.rs` sends random and damaged values to Node over a real
pipe, cut at arbitrary points, and both languages must agree on the value and its size, or on the error's
name. `tests/pipe.rs` plays a worker against the service's real `Session` in Node: runs side by side, host
calls, cancel, a stored state, and damage at the end.

`tests/pipe.rs` of `isotape-worker` sends damaged sessions to the real worker while programs run in it: it
goes on, or ends with the error's name.

`tests/starter.rs` of `isotape-worker` plays the service for the starter, with orders that are none among them, and
files that are none. `tests/file.rs` there sends places in the file, right and wrong ones.

`hostile-rounds.test.ts` puts a worker that breaks the protocol at random behind the real service, a process for each
tenant. Every result and host call says which run it was made for, and the test counts what the service holds.

A long run, for a change of the format or its readers: so many times the cases, from another seed.

```sh
ISOTAPE_TIMES=500 ISOTAPE_SEED=7 cargo test --release -p isotape-protocol
ISOTAPE_TIMES=50 ISOTAPE_SEED=7 cargo test --release -p isotape-worker --test pipe
(cd packages/isotape && ISOTAPE_TIMES=100 ISOTAPE_SEED=7 pnpm test)

cargo install cargo-fuzz
cd crates/isotape-protocol
cargo fuzz run -s none value -- -runs=100000000 -max_len=4096
cargo fuzz run -s none frames -- -runs=100000000 -max_len=4096
cargo fuzz run -s none message -- -runs=100000000 -max_len=4096
cargo fuzz run -s none session -- -runs=100000000 -max_len=4096
```

A `Uint8Array` is padded from 64 KiB on, which is more than these inputs have, so of the padding they only reach the
errors. Whole and damaged ones go through both languages in `tests/differential.rs`.

`-s none` lets it build with the stable compiler. The crate has no `unsafe` code for a sanitizer to
look into.

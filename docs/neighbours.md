# What one tenant can do to another

Read this when you weigh whether tenants may share a process, or how much one of them can take from the others. Which
[placement](api.md#placement) to choose, and the list of all known limits, are in the reference. How memory is counted
is in [memory.md](memory.md).

In all of this isotape knows tenants by the names you give. **One customer who comes under many names counts as many
tenants,** and gets around most of what is said here. So bound how many names one customer can have.

- [How long can others make a run wait?](#how-long-can-others-make-a-run-wait) In the [line](#in-the-line-for-a-place),
  for a [process](#for-a-process), for the [spare process](#for-the-spare-process), for [room in the
  heaps](#for-room-in-the-heaps-with-few-processes), for a [program that does not
  stop](#for-a-program-that-does-not-stop), for an [isolate made ahead](#for-an-isolate-made-ahead)
- [Can a tenant end the runs of others?](#can-a-tenant-end-the-runs-of-others) By [not
  stopping](#by-a-program-that-does-not-stop), by programs that [work together](#by-programs-that-work-together), by the
  [memory of the process](#by-the-memory-of-the-process), by [working memory, machine code or
  heaps](#by-working-memory-machine-code-or-heaps), by its [memory
  mappings](#by-the-memory-mappings-of-the-process), by the [memory of the machine](#by-the-memory-of-the-machine), by
  [threads](#by-threads), by [the starter](#by-the-starter)
- [Can a tenant wear out processes?](#can-a-tenant-wear-out-processes)
- [Can a tenant slow others down?](#can-a-tenant-slow-others-down) By [texts](#by-pushing-out-their-source-texts), by
  [compiled forms](#by-compiled-forms), by [small blocks](#by-small-blocks-in-shared-process), by [functions of
  WebAssembly](#by-functions-of-webassembly-in-shared-process), by [large bytes](#by-large-bytes), by [large strings and arrays](#by-large-strings-and-arrays-in-shared-process), by [your event
  loop](#by-your-event-loop), by the [isolate made ahead](#by-taking-the-isolate-made-ahead-in-shared-process)
- [What can a tenant learn about others?](#what-can-a-tenant-learn-about-others) And [when a program has broken out of
  V8](#when-a-program-has-broken-out-of-v8)

## How long can others make a run wait?

**Short:** with a `maxProcesses` of at least `maxRuns`, as by default, a run never waits for programs of others to end,
but for its turn in `maxRuns`. With fewer processes it can wait for one run after another, each up to its `wallMs` and
[some time more](#for-a-process). Waiting before the program begins is in `usage.waitedMs` and counts against no limit.
A `signal` ends it, with [one exception](#for-an-isolate-made-ahead). A program at work can have to wait too, and that
counts for its `wallMs`: for [the garbage of others, or its turn once it has come to its
`heapMiB`](#by-large-strings-and-arrays-in-shared-process), for [room for machine
code](memory.md#who-gets-the-room-for-machine-code), and past 5 seconds for [an isolate made
ahead](#for-an-isolate-made-ahead).

### In the line for a place

Runs that wait for a place in `maxRuns` or for a process stand in one line. Those of one tenant get their places in the
order of the calls. Programs that run at the same time may begin and end in any order: if one must come after another,
wait for the result of the first.

A tenant at its own maximum does not hold back the others, except that its process stays for its next run if that is
ahead of theirs. That goes also while a [compiled form](api.md#calling-the-same-function-many-times) is made there: the
others wait for that too, usually some milliseconds, and about a minute at most if a program has broken out of V8 and
owns the process.

A tenant can also be at its maximum because the memory of a large program that has ended [is still being given
back](memory.md#when-is-the-place-of-a-run-free-again). Nobody else waits for that, with one exception. If another
tenant needs a process, and nothing else runs in that one, isotape ends it at once and starts a new one in its place: a
process that has had a tenant never runs a program of another, but in `'shared-process'`. The exception: if a compiled
form was made after the same run, the process stays, as above, until the memory is free too, about half a second more
at the most that we have seen. In `'shared-process'` the next run of another tenant begins beside it. Only if the heaps
of a process are full [does it wait](#for-a-program-that-does-not-stop) until such a program is gone, about half a
second at the most that we have seen.

Tenants with waiting runs take turns, whether places in `maxRuns` are short or processes. While a run is the next of its
tenant, each other tenant gets ahead of it at most once with something it could have used. That is one run, or up to
`maxRunsPerTenant` at once if that tenant has just got a new process. Runs that take nothing the waiting one could use
do not count, and there may be any number of them: while its tenant is at its own maximum, while it needs a process and
the others have theirs, or while the process of its tenant has no heap left for it or is kept for a tenant ahead. For
the heap of processes that all tenants share there are [other rules](#for-room-in-the-heaps-with-few-processes).

A run that is [handed back](#for-a-process) by its process waits for another turn. That happens to a run twice at most.

Turns count runs, not time: a tenant with long runs keeps its places as long as its limits allow, so keep
`maxRunsPerTenant` below `maxRuns`. A customer with many names gets many turns.

**Setups of `prepare`** do not wait for runs, nor runs for setups: there are up to `maxProcesses` more processes while
setups run. Further setups wait, and start in the order of the calls. With `cacheDirectory` it is the order in which
isotape has found that there is no file for them.

### For a process

**Short:** isotape ends an idle process of somebody else, or starts a further one. If it can do neither, the run waits
until a process is idle. Processes that take no more runs hold nobody's place.

When the next run needs a new process and `maxProcesses` exist, an idle one is ended: the longest idle of those no run
waits for, or else the one whose tenant's turn comes last, if that is after this one's. If there is none, the run waits
until a process is idle, and others may use the free place in `maxRuns` meanwhile. The process that is to be idle first,
of those whose own tenant is not ahead, gets no new runs until then, so runs of its tenant wait too; only one that has
just been started still takes runs until it is ready, and the [spare one](api.md#processes-and-keepready) as many as can
begin together when their tenant gets it.

**`maxProcesses` counts the processes that take runs.** One that takes no more, because of a [program that does not
stop](api.md#programs-that-do-not-stop), because it is [worn out](#can-a-tenant-wear-out-processes) or because it has
had 50,000 tenants, goes on with the runs it has, and the next run gets a new process at once: nobody waits for the old
one, whoever's it is. If it has no run left, its place is free as soon as the system has ended it.

A run that was handed back twice, as told below, gets a process that takes no other run. So does one that found [no
room](#for-room-in-the-heaps-because-of-a-program-that-goes-on) once, if all runs of its process are of its own tenant
or no other process can be had, each run of a tenant that has [worn out](#can-a-tenant-wear-out-processes) one of all,
and for a while each run of a tenant that ever was in one of all that came [past its
bound](#by-the-memory-of-the-process), or that had a program that [did not
stop](#by-a-program-that-does-not-stop). Those do not count either.

All processes for runs together are at most the larger of `maxProcesses` and `maxRuns + 1`, and one more with the spare
process: [the numbers](api.md#processes-and-keepready) are there. If that many exist, a run that needs a new one takes
the place of an idle one too, however few of them still take runs. So a tenant with many old processes can take the
places of idle processes of others, whose next run then pays for a start.

**Processes for one run hold no place in `maxProcesses`,** so no other tenant waits for one of them to be free. Their
runs count toward `maxRuns` like all others. Their tenant has at most `maxRunsPerTenant` runs at a time, as always: if
it has those, its next run waits for one of its own, and the runs of others go ahead. If there are as many processes as
[there may ever be](api.md#processes-and-keepready) and a run may start, one of them is idle or about to be gone. The
new one waits until the system has ended that, and takes its place, unless it gets the [spare
one](api.md#processes-and-keepready).

**Whatever one tenant does to the processes, the runs of others begin,** as long as the system has room for [processes
and threads](#by-threads). A process that takes no more runs may hand back those it has not begun, and one whose
programs hold too much heap [sends back](#for-room-in-the-heaps-because-of-a-program-that-goes-on) what has no room;
what no process had begun waits for another turn of its tenant, and what had no room goes on as told there. After the
second time a run gets a process of its own, where no other program can come before it. So a run is handed back twice at
most, however often a tenant repeats it. A [spare process](api.md#processes-and-keepready) that never was up does not
count there: no program had anything to do with that.

**How long a run waits for a process.** With a `maxProcesses` of at least `maxRuns`, as by default, it never waits for
programs of others. If there are as many processes as there may be, it can wait for a [compiled
form](api.md#calling-the-same-function-many-times) that is being made for a tenant ahead of it in line: that tenant's
next run gets the process then. This is usually far below a second, and about a minute at most if a program has broken
out of V8 and owns the process.

It may also wait for its own process to start, and before that for the system to end the one whose place it gets, mostly
a moment. isotape sets no limit to that: if the system never ends that process, the run waits until you abort its
`signal`. It does not wait like that for a [spare process](api.md#processes-and-keepready), nor if it gets the spare
one.

Otherwise every process may be busy with runs of others. Then it waits until one is idle, and so does each tenant ahead
of it in line. A process is idle when its runs have ended and it has taken the answers that were on their way to them.
Before the `wallMs` of a run begins, its process has to start if it is new, and to read what the run was given: with a
large `input` or new shared bytes that can take longer than the program. isotape ends a process that is late: a new one
that is not up after about 30 seconds, and one in which a run is not over about 10 seconds after its `wallMs`, or 40 if
the process is slow to read what the run was given. A process that is stuck while something is sent to it has 30
seconds. A tenant can bring such a wait about at each of its turns, so where strangers share few processes, keep
`wallMs` and what runs are given small.

The starter starts one worker after another. So the first process of a tenant may wait until those of others have
started that were asked for earlier: at most the larger of `maxProcesses` and `maxRuns + 1` for their runs, the spare
one, and `maxProcesses` for setups. That is the time the system needs to start so many programs. What runs in them, and
how long, is no part of it. The order to end a process waits in the same line. If one of these orders is not answered
within 30 seconds, isotape ends the starter, and with it the workers of all tenants, on macOS with [one
exception](api.md#macos).

### For the spare process

**Short:** no tenant has a right to it, and as a rule nobody waits longer than with `keepReady: 'nothing'`: only a
tenant whose spare process does not start waits some seconds more, and then also for its next turn if all of
`maxProcesses` are taken.

- **Who gets it.** No program has run in it. The tenant that gets it keeps it like any other, and it never becomes the
  spare one again. If several new tenants come at once, one gets it and the others wait for a start. If all of
  `maxProcesses` exist, the tenant drives out an idle process as usual, but does not wait for the end of that one. With
  more active tenants than `maxProcesses` it helps while they come one by one, and no longer if starts take all the time
  of your processors. Nobody has a right to it. A tenant can keep it from the others: its programs crash their process,
  or do not stop, or go on in one that is [worn out](#can-a-tenant-wear-out-processes), or take so much heap that its
  other runs get processes of their own. So can a customer who comes under ever new names. Then other new tenants wait
  for a start, as if there were no spare process. It costs them that time, never a place.
- **When it starts.** Not before your first run. isotape starts one when the first runs in the process of each tenant
  have ended or have gone on for one to two seconds, and while there are no more processes than `maxProcesses`. Old ones
  that still have a run count here, and those that the system has not ended yet. So there is one process more, never
  two.
- **When it ends.** With `close()`, or when no run has begun for `idleProcessMs`. It does not keep your service from
  ending, but for the moment in which it is [sent an environment](api.md#an-environment-that-stays-loaded). If your
  service has pauses longer than that, each time two processes start where one may do.
- **If it does not start.** One that is not up a few seconds after its start (5, and up to 2 more until isotape sees it)
  is ended. If it breaks by itself, the next one comes ten seconds later at the earliest, and an environment that the
  broken one had is loaded again only after a tenant that got a process since then has begun from it.
- If a tenant had the spare process before it was up, the runs of that tenant get a process started for them, and only
  if that one does not start either do they reject. They leave the old one when isotape ends it. Neither they nor others
  wait until it is gone, which can take long if it hangs in the system. Until then there is no new spare process. If all
  of `maxProcesses` are taken, the runs wait for the next turn of their tenant, and there is no new spare process before
  they have one of their own. If the sandbox is missing, the other process has none either, and the runs reject with
  `ISOTAPE_SANDBOX_UNAVAILABLE`. A run that is to have a [process for itself](#for-a-process) gets the spare one only if
  that is up already.

### For room in the heaps, with few processes

**In `'shared-process'` a run waits for others to end, for want of heap, only if `maxProcesses` is below `maxRuns`.**
Otherwise there is a further process for each run that has room in none. Before that it may wait [a quarter of a
second](#for-room-in-the-heaps-because-of-a-program-that-goes-on) in each of two processes. With a `maxProcesses` below
`maxRuns` it waits when there may be no more processes, and later runs that have room go ahead of it. With
`maxProcesses: 1` there is one for all, but for those that take no more runs and those for one run alone.

Two rules see to it that nobody waits for ever, and that runs of up to 1440 `heapMiB` do not wait for one tenant alone:

- *One tenant's runs take at most half of the heap of all processes together,* which is `maxProcesses` × 1792 MiB. One
  run is always allowed. Its next runs wait for its own, but not for those in processes that take no more runs. So what
  one tenant holds never keeps a run waiting whose `heapMiB` is at most 1440, less what its environment wastes. With
  `maxProcesses: 1` that is less by what the environment of the other tenant's run wastes too, if that one is large: 632
  at most, and next to nothing for most. The rule holds for a tenant that is alone too. With `maxProcesses: 1` and
  without such waste, so many of its 8 runs are at work at a time:

| `heapMiB` | up to 176 | 256 | 448 | 900 and more |
|---|---|---|---|---|
| Runs at a time | 8 | 5 | 3 | 1 |

A tenant can get around this, but takes no room from others with that: if one of its programs takes more than counts,
its next runs [find no room](#for-room-in-the-heaps-because-of-a-program-that-goes-on) and get processes of their own,
which do not count here. Then all 8 can be at work, also with a `heapMiB` of 1500 for seven of them.

- *A large run gets its turn.* It comes when `maxRuns` others have started while none of its tenant's was at work, and
  those ahead of it in line that have room still go first. Then one process takes no new runs until this one has room
  there, and that is when enough runs in it are over, each ended [in time](#for-a-process). Meanwhile runs that have no
  room elsewhere wait too. That goes for one run at a time, and `maxRuns` others start before it is the turn of the
  next. If the process ends or takes no more runs before that, the same run gets another one kept. A run that is
  cancelled when one is kept for it had its turn, and the next run of its tenant goes behind all that wait. So with
  several tenants whose runs are large, the last one waits for all before it.

These are starts and not time. If two tenants fill a process with runs that take all of their `wallMs`, `maxRuns` starts
take about `maxRuns / 2` times that: with `maxProcesses: 1` and the other options as they are by default, 170 seconds
for a run with `heapMiB: 2048`, and as much again for each such run whose turn is before. One tenant with several
smaller runs can bring about a part of that, 60 seconds in a model. A run that is [handed back](#for-a-process) just
after its turn waits for another one. More processes make it less.

Where runs take milliseconds, `maxRuns` of them are soon over, and the process may then be kept until the longest run in
it ends. So with `maxProcesses: 1`, a tenant that always has one large run waiting can keep the short runs of all others
waiting for most of the time. Where that matters, let `maxProcesses` be as high as `maxRuns`, or keep `heapMiB` of all
runs small ([#234](https://github.com/rifty-labs/isotape/issues/234)).

A run that has room goes past up to 99 tenants whose next runs have none: at the 100th isotape looks no further, or at
the one whose turn it is if that is behind. Behind so many it waits until enough of these have had their turn, each for
up to its `wallMs` if they need a process one after another. So do not let one customer come under many names.

### For room in the heaps, because of a program that goes on

**Short:** the run does not wait for that program to end. If a process has no room for it, it may wait there until
programs are gone that had ended before it came, and then for a quarter of a second at most: for memory that V8 may be
about to free, or for an isolate made ahead that has to go. Then the process sends it back. After two such processes at
most it gets one of its own.

> ⚠️ **That bound does not hold today in these cases** ([#535](https://github.com/rifty-labs/isotape/issues/535)). No
> other program goes on in the process then, and the run waits until what is in its way is gone:
>
> - A program that ended after the run came still has heap that the run needs.
> - There is room in all, but no free piece that is large enough, or V8 has yet to close pages.
> - While the run waits for such a piece or such pages, a program that was stopped and [does not
>   stop](#for-a-program-that-does-not-stop) takes more heap.
>
> Mostly that is some milliseconds. The longest time for the memory of a program to come back that we have seen is
> [about half a second](memory.md#when-is-the-place-of-a-run-free-again), measured for that and not for this wait.
>
> In the default placement it can be about 4 seconds, or somewhat more, after a program that does not stop, counted from
> when its end is said. The thread of that program is given up sooner once it has worked for 0.9 seconds after the stop,
> full collections of garbage not counted. We measured 3.97 to 4.01 seconds in 12 rounds of the second case, on one Linux
> machine, with everything on one processor beside 7 busy programs, so take them as hints. In `'shared-process'` the
> process of such a program takes no more runs at once, and the run goes to another one.

Programs can hold more of the heap than isotape plans with, and stay within their `heapMiB`: with [large strings and
arrays](memory.md#how-are-heaps-counted) they take twice that, and many times that with arrays that they have made
shorter. So one program with the default `heapMiB` can take nearly all there is in a process. If a run finds no room
because of that, its process sends it back at once. If only pages are missing that V8 may be about to free, it waits for
a quarter of a second first. The same goes for the room of the [isolate made ahead](api.md#what-a-run-costs), which goes
then, and for [the little more](memory.md#how-are-heaps-counted) that stopped programs can have until they end: beside
many of those a run is sent back more often. A run also goes back if there is room in all, but no free piece is as large
as its `heapMiB`, or as 1 GiB if that is less, and 256 KiB more: V8 needs one for a large array or string. That is at
once too, unless the isolate made ahead is on its way out: then it waits as long for that. So a run with a large
`heapMiB` is sent back more often, and some hundred MiB of one other program can be enough for that with the default
one.

What becomes of the run:

- In `'shared-process'` it goes to another process, or to a new one. If `maxProcesses` allows none, it gets one of its
  own, which has no place in `maxProcesses`. After the second time it gets one of its own in any case. So what other
  tenants hold costs it two such ways at most, each with up to a quarter of a second for what V8 may free, and the start
  of two processes.
- In the default placement it gets a process of its own at once.
- It waits behind nobody, whoever else needs a process or has no room. Only [`maxRuns` and
  `maxRunsPerTenant`](api.md#isotape) still hold: if `maxRuns` programs are always at work, those ahead of it in line
  start first each time it was sent back, one run of each tenant.

As long as a program goes on there that was there then, the next runs go to other processes first. Where there is no
other and may be none, they are sent to that one all the same: only there it is known whether they have room, and small
ones often do. So a program with large strings and arrays keeps nobody waiting for its end, but each run beside it may
cost you one more process for as long as it goes on.

Before its own process sends it back, or begins it, a run may also wait until programs are gone that had ended before it
came, see [there](#for-a-program-that-does-not-stop). `usage.waitedMs` has all of this, and the run's own time limits
begin after it.

### For a program that does not stop

**Until such a program is gone, it takes one of its tenant's `maxRunsPerTenant` places,** though its run has ended for
you. It takes none from other tenants. The place is free as soon as the thread is back, or else when the process has
ended: at once if no other run is in it, or else with the last of them, after 14 seconds at most. With
`maxRunsPerTenant: 1` the next run of this tenant waits for that. In `'shared-process'` the others in the process can be
those of other tenants, and it waits for 10 seconds at most, however long theirs may go on. Only a program that has
broken out of V8 and owns the process can make that about 17, there also for a tenant that has done nothing. Or about a
minute, if it says that a [compiled form](api.md#calling-the-same-function-many-times) is being made, or that it still
gives back memory.

**A run that waits for such a thread** waits 4 seconds at most. Then it begins, or goes back to the queue for another
process, where it may have to wait for a place. If it needs the heap of that program, it also waits until V8 has taken
that down. All this is in `waitedMs`, and never in `wallMs`. With `'shared-process'` nobody [waits for such a
thread](#by-a-program-that-does-not-stop).

**Your service does not rely on the worker process to end a run.** One that does not end a run within about 10 seconds
of its wall limit or of your cancel, or reads nothing for 30 seconds, is ended, and its runs are `'lost'`. After the
wall limit it has 30 seconds more while it has not read all of the `input`, of the shared bytes in it or of the prepared
state. A process that has not made a [compiled form](api.md#calling-the-same-function-many-times) within a minute, or
has not given back the memory of a program that has ended, is ended too. In `'shared-process'` the runs of others in it
are `'lost'` then. A program can bring that about only if it has broken out of V8 and owns the process, and then it can
end the process at once anyway. Else it takes a machine that hardly gets to it for a whole minute.

### For an isolate made ahead

**Short:** as a rule a quarter of a second at most beside other programs. A program that is at work already can stand
still for longer: 5 seconds of that count for no limit, the rest for its `wallMs`. With `keepReady: 'everything'` a run
that starts from an environment can have to wait until a load is over.

In `'shared-process'` runs do not wait while an environment is loaded ahead for another tenant: that has a thread of its
own, and begins only if every run that isotape can still accept there has its room beside it. There is one exception. If
the heaps run short of room, or have no piece of 1 GiB free, the isolate made ahead goes. So does a large one [when a
program has to go past its part](memory.md#what-does-an-isolate-made-ahead-take). A run that needs the room just
then waits until it is gone. If other programs go on there, it waits a quarter of a second at most and then [goes to
another process](#for-room-in-the-heaps-because-of-a-program-that-goes-on).

A program that comes to its `heapMiB` while that isolate goes, for whatever reason, waits until it is gone. If its
environment is still being loaded, that has to end first: it takes as long as that environment takes to load for any
run. The slowest that we built, 3 million empty arrays, took 0.18 seconds to load and go, a hint from one machine; a
slower or a busy one takes longer. It can be the environment of another tenant.

If the program is at work already, it stands still meanwhile. That does not count for its limits, and `usage` has it in
`waitedMs`. But no more than 5 seconds of such waits are taken off for a run, all of them together: the rest counts for
its `wallMs`, so nobody can go on for ever with them. If it is stopped meanwhile, for instance by its `signal`, its run
ends when the wait is over. What is left of the 5 seconds is not counted for the time it has to stop either. After that
it is like any program that [does not stop](api.md#programs-that-do-not-stop), and the other runs of its process have 10
seconds to finish. The wait is shorter if V8 cannot go on with one of the threads of the process, so that the process
takes no more runs: from then on a program waits a quarter of a second at most, even if that environment is still being
loaded.

A program can also stand still because V8 has to give back memory that it keeps, and another thread of the process is
having it do that already: they go one after another. That wait is part of the same 5 seconds.

**With `keepReady: 'everything'` those waits can be longer.** How long is up to the environments that you prepare, and
to how busy the machine is, also with programs that begin meanwhile. The slowest that we built, 17 million empty arrays,
took six times as long as the 3 million above in the same test. `ArrayBuffer`s come on top of the 360 MiB that such an
environment can take, and take time too, above all many small ones. So a load can last a second or more, and longer than
the quarter of a second for which a run waits beside others: a run that needs just that room then goes to another
process.

One that starts from an environment itself, and finds no piece of 1 GiB beside it, waits until the load is over, also if
you abort its `signal`. A tenant can cause one load after each of its runs from such an environment, one at a time, and
none while the programs there leave too little room for all runs that can still be accepted. Before a load isotape may
also have V8 give back the memory that it keeps of ended programs, at most once after each such run. The next programs
there, whoever's they are, then get new memory from the system, which takes a little longer.

## Can a tenant end the runs of others?

**Short:** in `'process-per-tenant'` not directly, but it can use up the memory of the machine, and after it has broken
out of V8 also its processor time and [threads](#by-threads). In `'shared-process'` yes, and again and again.

### By a program that does not stop

**In `'shared-process'` a hostile program can end the process for all.** JavaScript and WebAssembly can both keep V8
busy so that it does not stop when told, or fill its memory in one step. The process then has to go, and runs beside it
that need more than the 10 seconds left are `'lost'`, see [Limits](api.md#programs-that-do-not-stop). No run waits for
its thread: if that is not back one second after the stop, all next runs go to a new process. The others in the old one
have 10 seconds to finish, but for [some cases](#by-programs-that-work-together); those that do not are `'lost'`. Those
that have not begun go back to the queue. Each time costs the others the start of a process for each process of all in
which its tenant had a run, and a run that was handed back another turn.

**After that its tenant is separated for a while:** each of its next runs gets a process of its own, which takes no
other run. If it does the same there, it harms only itself. If several tenants lose a program in one process, each of
them is separated, and nobody else is.

Its runs that a process has been sent before that stay where they are, at most `maxRunsPerTenant`. If some are in other
processes of all, these take no new runs any more. **So under one name a tenant can do this only to runs that are beside
its own when isotape hears that the first program is lost,** in each of these processes once. It can come back when the
time is over, about twice in eleven minutes at the most, and under new names again and again.

- *For how long.* As [after a process that has too much memory](#by-the-memory-of-the-process): one minute, if one of
  its runs in that time has had its process to itself, came to an end, and did stop. Else 10 minutes. Also 10 minutes,
  from the last time, if it does it again within ten, or if nobody else was ever in that process.
- *What it costs.* Each of its runs waits for the start of a process, and compiles its program anew, which counts for
  its `cpuMs` and `wallMs`. Its texts, prepared states and shared bytes are sent anew. It never waits for a process
  because of this, and no run is lost for it.
- *It can happen to a tenant that means no harm.* A program with a large full heap can need more than the second it has
  to stop, and so can any program on a machine with too few processors or with all of them busy, or if the machine or
  its container stands still for a second just then. A raised `cpuMs` makes it likelier, because a program that grows
  without end then gets as far as a full heap. So leave `cpuMs` low in `'shared-process'`, and use
  `'process-per-tenant'` for programs that need more. It can also be the doing of others: a program that has to stop can
  [get its turn too late](memory.md#why-did-a-run-end-with-lost) beside others that collect garbage. **A hostile tenant
  can bring that about.** With enough programs at work it takes the processors that a program of its neighbour needs to
  stop in time. Then the neighbour is separated, and the hostile tenant is not, so it can go on with that under one
  name. isotape cannot tell these from an attack.
- *A program that has broken out of V8* can say in its process that programs are lost there, also of other tenants, but
  only of those that have a run in it. Then these are separated, and their other processes of all take no new runs.
- *When nobody is separated.* If V8 finds an error in itself, or the system ends the process, all its runs are lost at
  once, and nobody knows whose doing that was. Nor does isotape know it if V8 finds [no place for an empty
  isolate](memory.md#why-did-a-run-end-with-lost), or if a thread is lost only after the end of its program, while it
  gives back memory or makes a [compiled form](api.md#calling-the-same-function-many-times). We know of no program that
  brings the last of these about.

Which programs do not stop is under [Programs that do not stop](api.md#programs-that-do-not-stop).

### By programs that work together

**In `'shared-process'` programs that work together can take the 10 seconds to finish from their neighbours too,** but
only while all in the process hold [more than 3 GiB of working memory](memory.md#past-3-gib-of-working-memory). V8 may
then be unable to go on with one of them just while that one holds something that all programs in the process share. The
process has to end. A neighbour that needs the same thing stands still until it does, and its run is `'lost'`, however
little it had left to do. One that does not need it has its 10 seconds as always. One tenant with several runs at once
is enough. In the default placement only runs of the same tenant are in that process: use it where that matters.

**Very many imports of WebAssembly are not enough for it.** V8 has one list of the kinds of functions that modules
import, for the whole process, and copies it when it has to grow. So that a program always has room for that, there are
two bounds: one program can have [65,536 imports](api.md#webassembly) over all its instances, and when ended programs
have left more than 320 MiB in V8, nothing begins any more in the process, also no run that was on its way to it. It
takes no new ones [from 256 MiB on](#can-a-tenant-wear-out-processes). So a longer list never takes more than 128 MiB,
whoever fills it.

⚠️ That bound rests on what isotape estimates ended programs have left, from a sample of their memory, not on a count of
the entries in the list. With an honest sample there is room to spare: in our test, programs that each leave 60,000 new
entries stopped beginning before they had left 70 percent of what the bound allows. For a program that sets out to get a
low estimate, "never" is not proven: [#549](https://github.com/rifty-labs/isotape/issues/549).

**Very many functions of WebAssembly are not enough either.** V8 has a table with a place for each of them, for the whole
process, and it cannot grow. V8 opens it in pieces, some two thousand in all, and nobody can stop V8 once it makes a module or an
instance. So before that isotape reads how many pieces are open, and adds the most that all modules and instances can
still open that are being made: a module as many as its functions fill and 17 more, an instance one for each import. That
is not only on paper: one with 1,500 was seen to open 215. If the sum leaves fewer than 64 pieces, or 304 for a larger one, there is no room.

The full collections of all programs open some too. V8 takes the list of free places away for each, and a module that is being
made just then opens a piece it does not need. So each collection counts as one piece while it lasts. If there is no
room for that, [it waits](#by-functions-of-webassembly-in-shared-process).

**So a module or an instance can be refused because of others:** it is a `RangeError` then. No run ends by that, and isotape
[replaces the process](#can-a-tenant-wear-out-processes). Before that it waits for the others for about a fifth of a second. That
is far longer than an instance takes, but V8 asks a program for its imports while it makes one, and the program can stay
there. Its room is kept for it all that time. A program that makes the next one there can find no room only for what it is still
making itself. That is a `RangeError` for this program and nothing else: the process stays. Small ones still find room beside it: a module with up to 500,000 functions, or an
instance with up to 80 imports.

### By the memory of the process

When a process has more memory than [its bound](api.md#a-whole-process-has-a-bound), programs in it end. **In
`'shared-process'` nobody is chosen: all runs of the process end,** and for a while each tenant that ever had a run in
it has processes of its own. **So a hostile tenant can end the runs of all others in its process once,** and under new
names again and again. A run that has its process to itself, like all runs of a tenant in the default placement, never
ends for this because of another tenant. Use the default placement where that matters. It can still be `'lost'` by [the
memory of the machine](#by-the-memory-of-the-machine) or [by threads](#by-threads).

**Before the bound,** one tenant in `'shared-process'` can have the process of all replaced. For that it has to fill it
to less than 256 MiB below [its bound](api.md#a-whole-process-has-a-bound): with 20 runs in it to 10.7 GiB, and when it
is alone there to 1.8. What it costs the others is the start of a process, for one of them, and that each compiles its
program anew there. It can do that again for each time it fills so much. Those inside go on.

**Past it, tenants are separated.** Nobody can say whose doing it was. So each tenant that ever had a run in it, also if
that is over, or was sent one that had not begun, gets processes of its own, one for each run, which takes no other and
ends with it. Whoever filled it may have ended just before the others had to. Whoever did it harms only itself then.

- *For how long.* One minute, if one of its runs in that time has had its process to itself, came to an end, and that
  did not come near its bound. One that was cancelled does not count. Else 10 minutes. A tenant that brings a process of
  its own near its bound or past it, or a process of all past it that nobody else was ever in, is known to have done it:
  10 minutes from the last time. So is one that was there when the same happens to another process within ten minutes.
  That can be an honest one too, if a single run of it takes 1.8 GiB, or if it was there twice by chance. A program that
  ends for [working memory or machine code](#by-working-memory-machine-code-or-heaps) alone separates nobody: the one to
  stop is chosen by what its tenant has.
- *What it costs an honest one.* Each run waits for the start of a process, and compiles its program anew, which counts
  for its `cpuMs` and `wallMs`. Its texts, prepared states and shared bytes are sent anew too. It never waits for a
  process because of this, its own or anybody's: see [Processes for one run](#for-a-process). There can be [more
  processes](api.md#processes-and-keepready) than `maxProcesses`, up to `maxRuns + 1`.
- *What it does not stop.* A hostile tenant that comes under new names is never the one that is known. It can end the
  runs of all in a process again and again, and keep all tenants separated. The service then runs like one with a
  process for each run. Do not let one customer come under many names, or use the default placement.

An honest program can end for this too: [two cases](memory.md#can-an-honest-program-end-for-what-others-left).

### By the addresses for buffers

A process has 16 GiB of addresses for all buffers of up to about 960 KiB and for V8's own blocks. What is taken of them is
never given back, also when the memory is, but for what V8's own blocks of more than 960 KiB have. Programs can take
many with little memory in them. Without a rule the process would crash when the last ones are gone. **In
`'shared-process'` one tenant can use them up for all.** What that costs the others, step by step:

- *When half of them are taken,* the process takes no more runs and is replaced. Those inside go on. The others lose
  the start of a process, as [before the bound](#by-the-memory-of-the-process).
- *From then on* each program there has an equal part of the next 4 GiB, with eight at once 512 MiB. One that has used
  up its part gets a `RangeError` for each new buffer of up to 960 KiB, as long as the 8 GiB are taken, which mostly is
  until it ends. It takes addresses in pieces of 2 MiB, and **a piece counts for the program that opens it,** also if
  others use the rest of it. So beside others a program can get fewer buffers out of its part than alone: with buffers
  of 900 KiB we measured half as many. The buffers of a prepared environment count by their size instead. A piece that
  V8 takes for itself on another thread at the same moment can count for the program, too: then its part is used up
  sooner, though much of the 4 GiB is left. An honest program notices only if it uses up its part in the time it has
  left, or if V8 takes many blocks for itself, for whomever.
- *If V8's own blocks go on taking them,* which nobody can refuse, all runs of the process end with `'process-memory'`
  at 13 GiB, and each tenant that had a run there is [separated](#by-the-memory-of-the-process) for a while. So here,
  too, a hostile tenant can end the runs of all others in its process once, and under new names again.

In the default placement a tenant can do all this only to itself.

**Larger buffers** have addresses of their own and give them back. A program that is alone can have 1,024 of them at a
time. If there are several, each can have an equal part of that, with eight at once 128. **What each program can have for
certain is 64,** whatever the others have: one that was there first can keep more than its part until it ends.

**Runs from a [prepared environment](api.md#prepared-environment)** always have room for its buffers, whatever the others
hold. For that `prepare` takes no environment that leaves more than each program can have for certain.

### By working memory, machine code or heaps

**Working memory.** In `'shared-process'` a tenant who did nothing wrong can lose a program for it. This is about
working memory without [some pages for objects of `Temporal`](memory.md#what-do-objects-of-temporal-take). One program of
another tenant is enough: beside eight programs that hold 230 MiB each, one that takes 240 passes the bound of 2 GiB for
all in the process, and one of the eight ends. Past the bound, programs end with `'process-memory'` until the others
fit: those of the tenant who has the most at that moment, the largest first, whoever took the last of it. What its ended
programs left counts for a tenant. One that has no more than an equal part of the 2 GiB, shared by all tenants that hold
or have left some of it, loses no program for this, unless there are more than 3 GiB. For [the whole
process](api.md#a-whole-process-has-a-bound) that promise does not hold.

**Machine code.** Each program has a part of the room for it. A program within its part is never ended for the others,
but for some gaps. One with more can be ended because of another tenant in `'shared-process'`, though not before that
tenant's own programs as long as they have more beyond their parts together. How large the part is, and the gaps, are
under [Who gets the room for machine code?](memory.md#who-gets-the-room-for-machine-code)

**Heaps.** All heaps of a process share 4 GiB. In rare cases a program ends with `'memory'` though it is within its part
of them, because the others there have taken too much, or because what is free is in small pieces: see [Others had a
part in it](memory.md#others-had-a-part-in-it). In `'shared-process'` one tenant can do this to the others: use the
default placement where that must not be.

A process can also end because V8 finds [no place for an empty isolate](memory.md#why-did-a-run-end-with-lost). That is
rare. Should a tenant in `'shared-process'` find a way to bring this about, then each time costs the others what a
[program that does not stop](#by-a-program-that-does-not-stop) costs them.

### By the memory mappings of the process

Linux allows each process only so many [memory mappings](memory.md#how-many-mappings-can-a-process-have), often 65,530. In
`'shared-process'` hostile programs of one tenant can use them up. Then the process ends, and the runs of all tenants in it are
`'lost'`. In our tests programs came past 65,530 only with larger time limits than the default ones. With `vm.max_map_count` at 1048576 there are enough, by our
calculation. With less, your service hears the warning `ISOTAPE_FEW_MAPPINGS`.

### By the memory of the machine

When the machine or the container runs out of memory, worker processes end, and those of a neighbour can be among them,
also in the default placement. Which ones: [on Linux](memory.md#whose-runs-are-lost-then-on-linux), [on a
Mac](memory.md#on-a-mac). On Linux [a memory group for each worker
process](memory.md#a-memory-group-for-each-worker-process) keeps one that takes all it can from costing others theirs. It is an
option, off unless you ask for it, and not every container allows it.

### By threads

The [starter](api.md#life-cycle) looks at least four times a second how many threads each worker process has, and ends
one that has [more than isotape ever starts](memory.md#how-many-processes-and-threads-can-there-be). A program that has
broken out of V8 can start more. With [a group for each worker
process](memory.md#a-memory-group-for-each-worker-process), Linux gives it only a few more. **What stays open without
one:** between two looks such a program can start as many as the system allows. A start of a process that is refused then is tried again for one to two seconds, so as a rule it only takes
longer. But if another worker process needs a new thread in that quarter of a second, that process ends and its runs are
`'lost'`, or `run` rejects `ISOTAPE_WORKER_START_FAILED` if it was not up yet. And a program can do this again with each
run you give it.

What to allow is under [How many processes and threads can there
be?](memory.md#how-many-processes-and-threads-can-there-be)

### By the starter

One small process, the [starter](api.md#life-cycle), starts all workers of an `Isotape`, those of every tenant. Should
it be killed, all of them end with it, [on macOS](api.md#macos) with one exception. No program runs in it and no worker
can reach it. Two `Isotape`s have one each.

## Can a tenant wear out processes?

**Short:** yes. In the default placement only its own, and nothing changes for its next runs. In `'shared-process'`
mostly one with runs of others in it, which go on there with all their limits.

Some of what V8 makes for programs stays in the process when they are gone, see [WebAssembly](api.md#webassembly). When
it is too much, the process gets no more runs, and those in it have all the time of their limits. It holds nobody's
place, so nobody's run is ended for it. A run that was on its way to it begins there, or goes back to the queue: always
once programs have left more than 320 MiB. A process that comes near [the bound on its
memory](api.md#a-whole-process-has-a-bound) in `'shared-process'`, or whose runs all had to end for that, takes no more
runs either, but names nobody.

The table for [functions of WebAssembly](#by-programs-that-work-together) is another reason. A process is worn out when a
module or an instance has found no room there because of others, and also when V8 has more than 64 pieces open beyond what the functions and imports of all
programs in it need. That is looked at each time a program has made one. If there seem to be so many, V8 first closes the empty
ones in a full collection, and the program that has just made one pays for that with its `cpuMs`, whoever has opened them. That happens
without any bad intent too, such as after a program with a very large module is gone.

Which tenant is named depends on the reason. isotape keeps two sums for each: the pieces that it **holds**, because its programs
fill them or because they are kept for what it is making, and the pieces that it has **wasted**, opened beyond what its programs
needed. What it holds goes with its programs. What it has wasted stays, but is never more than all that is open in the process: isotape looks at that
each time a program begins to make something or has made it, and forgets the rest. So an old sum goes when the pieces are closed, and no program can have
it forgotten while its pieces are open.

- **A module or an instance has found no room:** the tenant that has more of both than all others together. What was asked for just then does
  not count, since the program has got nothing.
- **V8 has far more open than programs need:** the tenant that has wasted more than all others together. A large module that fills its pieces does not count.

A program can take long to make an instance, and others go on meanwhile. What the modules of other tenants need in that time is not
counted as its waste, as long as none of their programs ends meanwhile. But V8 does not say who has opened a piece. So what others waste
in that time is counted for the call too, and so is what other programs of the same tenant need. And if another tenant makes a large module just
then, some of its own waste may not be counted.

**In three cases isotape counts too much.** By chance they are rare, but a hostile tenant can try again and again:

- **Programs of other tenants end while a call goes on.** isotape compares only what the others need before the call and after it. So what they have
  opened meanwhile can be counted as waste of the call, but never more than the call could have opened itself.
- **One piece too many.** Both numbers are rounded up to whole pieces. So a call can be charged with one piece that another tenant needed.
- **A program ends just when isotape looks whether the process is worn out.** What it needed is in the sum no more, but its pieces stay open until the
  next full collection. If these are more than the 64 to spare, the process counts as worn out though nothing is wrong with it, and names the
  tenant that has wasted more than all others together, even if that is a single piece.

**The worst for a tenant that has done nothing:** in `'shared-process'` it is named, and until the old process is gone each new run of it gets a process
of its own. isotape ends no run for it and refuses no module. But each of these runs compiles its program anew, so one that only just fits can reach its limit:
see "What an honest tenant can lose by it" below. In the default placement the first two runs of a program in the new process do, and later
ones until its compiled form is ready: [When is a compiled form made?](memory.md#when-is-a-compiled-form-made)

**Why it stays so.** Whatever isotape forgave a call as another tenant's, a hostile one could use to hide its waste. We tried it for the one piece: 70 calls
that wasted one each, beside tiny programs under a second name, were charged with none. And pieces that a program has just left look like wasted ones. So
where it can, isotape counts too much rather than too little.

A module that failed needs no place, so what V8 has opened for it is wasted. **If no tenant has more than all others together, the process names
nobody,** and is only replaced.

**In `'shared-process'` one tenant can wear out processes in which the runs of others go on:** mostly one, more if there
are several at that time, and one more for each other tenant that has left more there. A worn-out process says whose
programs have left the most in it, whoever's was the last. For as long as such a process is there, no run of this tenant
goes to a process that others use: each gets one of its own, which takes no other run and ends with it. So it can wear
out only processes to which it had come before that. When none is left, because the runs in them have ended or because
they crashed, the tenant's next run goes to the processes of all again.

A program that has broken out of V8 could make its process name nobody, or another tenant instead, but only one that has
had runs in it: if it names any other, isotape ends the process.

So a tenant that does its worst can hold this much in its own name, with the default `maxRunsPerTenant` of 8:

| | Worn-out processes | What they keep of programs that are gone | Beside them |
|---|---|---|---|
| `'shared-process'`, all runs have room in one process | 1, until the runs in it have ended; one more for each that has had its 50,000 tenants and in which a run of this one still goes on | about 2 GiB | a process for each of its runs, at most 8, with what that run may take and nothing of those before it |
| `'shared-process'`, they need several | those it had runs in, each until the runs in it have ended | about 600 MiB each, up to 2 GiB for one | the same |
| `'process-per-tenant'` | at most 8, each with a run of its own that goes on | up to about 2 GiB each, together about 11 GiB, because it has only 8 runs for all of them | nothing more: its 8 runs are in them |

How that adds up: a process is worn out when programs have left more than 256 MiB. Those at work in it then go on,
whoever's they are, and each can leave up to 256 MiB more, or [896](memory.md#past-3-gib-of-working-memory) in rare
cases. These figures are calculated from the bounds. The way we know to leave much, imports of WebAssembly, comes to
some 7 MiB for each program, because it can have only [65,536](api.md#webassembly) of them.

Each lasts until the last run in the process is over, whoever's it is: at most the longest `wallMs` of those in it, and
what [a late process](#for-a-process) adds to that. A lower `maxRunsPerTenant` or `cpuMs` makes it less, a shorter
`wallMs` makes it end sooner. How many there can be where the runs of all need several: there are never more than
`maxProcesses` that take runs, and a worn-out one stays only while a run goes on in it, so no more than `maxRuns`. A
lower `maxProcesses` lowers that number, and with 1 it is one for each such tenant. What is worn out already does not
count in `maxProcesses`.

**Several hostile tenants wear out as much each.** So N of them can keep N worn-out processes and more, each with up to
2 GiB, for as long as a run goes on in each, and 256 MiB more for each program of another one that was at work there.
There are never more than `maxRuns` of these, by default 32: that would be more than 64 GiB, and takes about as many
tenants. So do not let one customer come under many names. What else helps: a smaller `maxRuns` or `maxRunsPerTenant`, a
shorter `wallMs`, or `'process-per-tenant'` for tenants you do not trust.

**What an honest tenant can lose by it.** A tenant that means no harm can be the one with the most, and then it loses
time. isotape goes by what programs have left and cannot know why. A hostile tenant can even bring that about, by
leaving just less than another one. Then that other one's runs each wait for the start of a process, and their texts and
prepared states are sent anew, and so are shared bytes, a copy for each run.

They have all their limits and share a process with nobody. But each compiles its program anew, as the first run in any
process does, and that counts for its `cpuMs` and `wallMs`: so set these for a first run, or one that only just fits can
reach its limit. All that lasts until the old process is gone.

The hostile one has the processes of all until it has worn out that one too, and is then the one with the most itself,
unless yet another tenant has left more. So for each process that it wears out beyond its own one, some other tenant
must have left more there than it: if nobody else leaves anything, more than half of all. That one then has up to
`maxRunsPerTenant` processes of its own as well. All together stay within [the bound for
all](api.md#processes-and-keepready). When the old process is gone, the same can happen again.

**The same without a hostile program.** In `'shared-process'` a process gets no more runs once it has had runs of 50,000
tenants. It goes on with those it has, like one that is worn out, but nobody is to blame, so nobody gets processes of
its own for it. No run is lost. The next one gets a new process at once, and takes longer by its start. Whoever comes
under many names can bring that about, once for every 50,000 of them. A tenant whose run still goes on in the old
process can have runs in the new one too, and wear out both.

## Can a tenant slow others down?

**Short:** yes, in both placements: all share the processors of the machine, your event loop and the room for texts and
large bytes in your service. In `'shared-process'` in more ways.

On Linux your service [has its turn on a processor first](api.md#who-has-the-processor-first). Among themselves programs have the same turn, whoever's they
are: a tenant with 8 that compute gets 8 times what one with a single program gets. `maxRunsPerTenant` bounds that, and `cpuMs` for
how long.

### By pushing out their source texts

Your service keeps the source texts of programs in one room for all processes, and each process has a room of its own
for them: [how large they are](memory.md#how-much-room-is-there-for-source-texts). A tenant with ever new texts takes at
most an eighth of a room from the others, and then pushes out its own.

⚠️ In the room of your service an eighth is not the most that it can take today: it can be half of the room, and more.
[What happens](memory.md#how-much-room-is-there-for-source-texts), and why it is so:
[#538](https://github.com/rifty-labs/isotape/issues/538).

**One customer with many tenant names** can push out more than an eighth, since isotape does not know that they belong
together. The text of an active tenant with at most an eighth leaves only if others use as much text as the whole room
holds between two of its runs. That is less work than it sounds: the texts need not be new, and runs of programs that
are kept already count as use, so a few names with much text are enough: about eight in one shared process, and about 64
with a process for each tenant and 4 GiB of heap, since a tenant keeps at most 8 MiB in a process. And each module
counts 4 KiB, however small it is.

A customer that goes on like that makes the other tenant's program be sent and compiled again at each run. That takes
some milliseconds for 50 KB and more for a larger one, and counts toward `cpuMs` and `wallMs`, so set these for a first
run. The same goes for the room of one shared process, 64 MiB. With a process for each tenant, a customer who keeps as
many names busy as there are places can also take the [place of an idle process](api.md#is-maxprocesses-too-small), and
the next run of that tenant waits for a new one.

**What helps:** bound how many names one customer has, and for each program the size of `code` and `modules` and the
number of modules. A larger heap for Node makes the room larger. With a process for each tenant, idle ones end after
`idleProcessMs`, and their texts leave the room with them.

Check the names too, before you make an object of them: V8 gets slow with thousands of names in one object that have
more than 16,383 characters each. Each module costs your service time in each run, also if it is not imported and was
sent before: it holds your event loop, and so every tenant. As a hint, on one machine that was about 3 µs for each, and
twice that when it is sent. So 1,000 modules are a few milliseconds, and 60,000 almost two tenths of a second.

### By compiled forms

A run that has ended keeps its part of the 4 GiB for [heaps](memory.md#how-are-heaps-counted) while its [compiled
form](api.md#calling-the-same-function-many-times) is made, and with it those of the modules it imports. None is begun
while the runs there and those that wait need more than half, or while one waits and no piece of 1 GiB is free, so
others wait only if the rest has no room for them, or no piece that is large enough: many runs that begin meanwhile, or
one with a very large `heapMiB`. They wait for the one form that is being made. The [bounds for a
form](memory.md#when-is-a-compiled-form-made) keep that work small, usually far below a second, but it is a bound of the
work and not of the time. A tenant can cause it again with each new source it sends twice, for one program at a time.
The run counts toward its `maxRunsPerTenant` until then, so all in all a tenant never has more threads at work than
that.

And while more than half is taken, no tenant gets a new form; with the default `heapMiB` that is from 11 runs at once
on. The same goes while the programs there have more than some 1.9 GiB of [working
memory](memory.md#what-is-working-memory) together, with what ended ones have left of it. One tenant can bring that
about within its limits, with 8 programs at once, and can keep it up with new ones. Forms that are there stay in use. A
text of another tenant that has none is compiled in each run until then, which counts toward its `cpuMs` and `wallMs`.

### By small blocks, in `'shared-process'`

After each run its thread gives back the [small blocks](memory.md#what-are-the-small-blocks-that-threads-keep) that the
program had freed. That takes a moment: at most 1664 of them, on a Mac 492, with the memory around each. It took less
than 0.1 ms, or up to 8 ms when a program had arranged it so. That was measured on a rented Linux machine, so take it as
a hint and not as a bound. No run of another tenant begins with it, and it is not on the `cpuMs` of the run. But a run
that needs memory from `malloc` meanwhile can wait almost as long, partly on its own `cpuMs`.

**In `'shared-process'` a hostile tenant can make the others wait so after each of its runs.** If several end at once,
their threads give the blocks back one after the other, so that others get a turn in between. A thread waits 100 ms for
that at most, so with more than about a dozen the last ones go together. Until then it keeps the room its heap had, for
which other runs [may wait](#for-room-in-the-heaps-because-of-a-program-that-goes-on). With 8 at once, all arranged so,
that took some 40 to 70 ms in all on rented machines, and the longest single wait of a neighbour was 12 ms. There the
smallest runs also take some 5% more processor time.

### By functions of WebAssembly, in `'shared-process'`

In each full collection of any program V8 goes through all free places of its [table of WebAssembly
functions](#by-programs-that-work-together), and that is on the `cpuMs` of that program. The table is for the whole process. So
**a tenant that has many pieces of it open and nearly empty makes the full collections of all others in the process slower.** In
a test written for this it was about 0.1 ms for each such piece. When there are more than 64 beyond what programs need, the process [takes no new
programs](#can-a-tenant-wear-out-processes). Those that are in it already keep the slow collections until they end, or the one
that has the pieces open does. At the most that is about 0.2 seconds for each full collection, with all pieces open. That
was measured on a busy machine, so take it as a hint and not as a bound.

**When the table is nearly full, a full collection can also have to wait for the modules of others.** It waits until there is room for
it, or until no module is being made. New modules find no room then, so nobody can make the wait longer, and the process takes no
new programs any more as soon as one was refused. Eight modules with a million functions each, made at the same time, took 0.93 seconds. The
table has room for 12 like that, so we expect up to about 1.5 seconds with these, which is **not measured**. After 5 seconds the
collection goes on in any case. The wait is not on the `cpuMs` of the program that waits, nor on its `wallMs` or on the time
it has to stop, for up to 5 seconds in all of its life. So its process is not lost for that.

### By large bytes

On Linux [large bytes](memory.md#where-do-large-bytes-lie) go through files in memory. **One tenant can hold all the
room for these files, up to 256 MiB, until its processes end.** All processes of a service share that room, and a
process keeps what it once had. Large inputs take it, and so do large answers of your host functions, which a program
can ask for again and again. A process stays as long as a run comes now and then. The others lose only speed: their
large bytes go through the pipe, and arrive the same.

**A [program that does not stop](api.md#programs-that-do-not-stop) keeps the large bytes it was given in that file**
until its thread is back or its process has ended, so for about 15 seconds after its run has ended, or 17 if it has
broken out of V8 and owns the process. Until then nobody else's bytes are written there. That counts for its own tenant,
whose next runs may find less room. It can also cost the others, for as long, because all files share one bound: their
large inputs may go through the pipe, and so may what your host functions return to them. That is slower, and never
fails or waits for it.

On macOS there are no such files, and [the first processes have faster pipes](api.md#large-bytes) than the others. A
tenant whose processes hold these places can cost the others that speed.

### By large strings and arrays, in `'shared-process'`

**A program that takes more than its [part of the heaps](memory.md#how-are-heaps-counted) interrupts the others for a
moment,** once less than 128 MiB is left beside the parts of all: isotape asks V8 what each of them has. That is about
one question to each of them for every 256 KiB that such a program takes, for as long as it runs. It may also take less
than its `heapMiB` in all and never be stopped. In a test written for this each of seven others was asked 332 times.

The part of a program is its `heapMiB` and 48 MiB more. **Programs that have more than their part wait for each other,**
also for those of other tenants. If such a program is inside one long step of V8's own code, such as a `map` over many
texts, and the room gets short, V8 collects all of its garbage there. It does so for one program after another, since
that takes room too, and each time takes as long as V8 needs for the heap of that one.

Nothing bounds this wait but the limits of the program itself: the order is not fixed, and one that had its turn can
come again. The wait counts for `wallMs`. A program that is stopped meanwhile, by a limit or by its `signal`, still ends
as told under [Programs that do not stop](api.md#programs-that-do-not-stop). But if its turn does not come within the
second that it has to stop, its process is [given up](memory.md#why-did-a-run-end-with-lost) with it, and the other runs
in it have 10 seconds to finish, but for [some cases](#by-programs-that-work-together). A program within its part never
waits for this.

**A program that has come to its `heapMiB` can wait too, for 3 seconds at most in all.** To stop an array or a `Map`
that grows, V8 can need [up to 256 MiB past its part](memory.md#why-did-a-run-end-with-lost) for a moment, and there is
room for one such program at a time. If another one has its turn, the next one waits before it is told to stop. In our
tests, on a machine that had other work too, one turn took less than a second, and most took less than 0.3. Many programs
need two. Of eight that came to it at once the last waited for about 2 seconds, and with much other work two or three
waited their whole 3. All were stopped, and none cost its process.

- **Turns go round by tenant:** next is whoever had none for the longest time. So a tenant with many such programs has
  another one wait for one of them, not for all. We let one tenant have eight such programs at work all the time, and
  another one start its own beside them, twelve times: none of those waited for more than 0.3 seconds.
- **The wait counts for `wallMs`,** not for `cpuMs`. It is over once the program is told to stop, by its `signal` or by
  a limit. An array or a `Map` that grows and is stopped while it waits can cost its process, because V8 does not get
  what it asked for.
- **If its turn does not come in time,** it goes on and gets what is free then. If that is too little, its process ends
  with it, as it would without the wait.
- **A program that has its turn and does not stop** keeps the turn and what it has taken until its process ends for it,
  as for any [program that does not stop](#by-a-program-that-does-not-stop). The others in the process that need a turn
  meanwhile wait their 3 seconds. So a hostile tenant can cost those that wait these 3 seconds, and the process that
  they were in.
- **If the process is at [its bound](api.md#a-whole-process-has-a-bound) just then,** what a program takes in its turn can
  bring it past that. Then the others in it can [end at once](#by-the-memory-of-the-process), with `'process-memory'`,
  instead of after the 10 seconds that they have when a process ends for a program that it cannot stop.
- **Near the end of V8's table of WebAssembly functions** the two waits can come one after the other: 3 seconds for the
  turn and then up to 5 for [the modules of others](#by-functions-of-webassembly-in-shared-process). If modules are still
  being made at the next collection, it can wait there again. A program that has its turn can stand there too. The
  3 seconds count for its `wallMs`. Of the waits for modules, up to 5 seconds in all do not.
  A program that is making a module takes the turn if it is free, but does not wait for it.
- **Who does not wait:** a program that neither has come to its `heapMiB` nor asks for more than its part, but for one
  case. If V8 finds no place for an object or for machine code because of the holes that others have left, it says no
  more than for a full heap, and such a program can wait here as well.

**In the default placement** only runs of the same tenant can wait for each other here.

### By your event loop

**While your service reads what a program sent, every tenant waits, in both placements.** After about 4 ms of reading,
whatever else waits on your event loop has its turn before your service reads on, from all processes together. But one
value is read in one go, so a high `valueBytes` lets one program hold your event loop for longer. As a hint, on
GitHub's runners the slowest kinds, objects whose names or numeric keys are all different, took 3 to 5 ms for each MiB
of `valueBytes`: about 40 ms for one value with the default, and by that seconds with 1 GiB. Several programs that send
at the same time do not hold it for longer than one, but each of them, and your own, waits for the others: usually
about those 4 ms and one piece from each process that sends, each time, and up to 2 ms more for each of them if they
come in the worst order. A piece has at most 64 KiB, but the last one of a large value takes as long as the whole value
does. The output of a program becomes text in one go too, up to `outputBytes`.

Of small messages only the time counts that isotape itself takes to read them. Your host functions run between them, and
so does what Node does for each. So if many programs call a host function that computes before it returns, all of those
calls that have come can hold your event loop one after another.

In `'shared-process'` one thread sends the [calls](api.md#host-functions) of all programs that go on computing. It looks
at them once a millisecond and waits for no program, so a tenant cannot keep back the calls of another. What it finds
for a run is at most 64 KiB, and at most `hostCalls` calls.

### By taking the isolate made ahead, in `'shared-process'`

The [isolate made ahead](api.md#what-a-run-costs) goes to the next run with the same `heapMiB` and `buffersMiB`, and the
same environment or none, whoever's it is. So a tenant can keep that gain from the others, for as long as it likes: if
it always comes first, if its runs have other limits or have to be stopped, or if its programs at work leave no
processor for the next run: one fewer than there are processors is enough, or one if there is a single processor. One
that sleeps in `Atomics.wait` counts as at work, so that costs it next to nothing. The runs of the others then make
their isolates themselves, as without it.

## What can a tenant learn about others?

**Short:** in `'shared-process'` whether others are at work, with which limits, whether from the same environment, and
whether a handle was used there before. From its start times it cannot learn whose runs they were, nor their code,
`input` or results. In both placements it can learn how busy the machine is, and about how much source text others have
brought, and with `keepReady: 'everything'` some more. A hole in V8 is another matter: in `'shared-process'` it can
expose [everything](api.md#placement).

**From how soon its runs begin.** In `'shared-process'` a tenant can learn from its own start times whether others are
working. Its next run begins sooner or later, depending on what the runs of the others in that process did since its
last one: whether they had the same two limits, whether one had to be stopped, whether their programs are at work now,
and whether the heaps are nearly full, or full of holes. If it can choose its limits, it can find out by trying which
`heapMiB` and `buffersMiB` theirs had. It cannot learn that way whose runs they were, nor their code, `input` or
results.

The environment tells as much. If a run begins sooner than it takes to load its environment, and the tenant's own runs
are not the reason, others have run from the same environment with the same limits there not long ago. It does not tell
when.

**In the default placement.** With the default placement the isolate made ahead tells nothing of other tenants: whether
there is one depends only on the process, and that has one tenant. The first run in a process is different if an
environment has [`keepReady: 'everything'`](api.md#an-environment-that-stays-loaded). From how long it takes, a tenant
can learn whether the last one that got a process, or the one before it, began from such an environment, and, if its own
run is from one, whether from the same and with the same limits. It does not tell who that was. A tenant that gets new
processes again and again, as with programs that do not stop, also learns roughly when.

If it must stay a secret that an environment is used at all, prepare it with `keepReady: 'auto'` or `'nothing'`. Then
the spare process does not load it, and a tenant learns at most that somebody has just got a process, because no other
stands ready yet. In `'shared-process'` no `keepReady` hides it: the environment is sent to that process once, and only
the first run from it waits for that.

**From a busy machine.** All processes share the processors of the machine. While others keep these busy everything
takes longer, the start of a run too, and a tenant can measure that, with an isolate made ahead or without it.

**From source texts.** What a tenant can still notice: that its own texts have left, and from that about how much the
others have brought, but not what. To somebody who knows how large a program is, the size can be a hint. With the
default placement it can notice this only of the room for all processes, when that is full. Tenants in one process do
not share source texts, even if they are the same: from the time of a first run one tenant could tell whether another
runs that program. So a text that ten tenants use is sent and kept ten times.

**From shared things.** A [prepared environment](api.md#prepared-environment) and [shared bytes](api.md#shared-bytes) go
to a process once for all tenants. Whoever gets the same handle as another may notice that it was used there before. If
that must not be, give each tenant a handle of its own.

**From the file for large bytes.** On Linux [large bytes](api.md#large-bytes) go through a file in memory that belongs
to one process and never to another. So in `'shared-process'` the tenants share that file as they share the process: a
program that breaks V8 can read there what others were given, also in runs that are over. By default it finds only the
bytes of its own tenant.

### When a program has broken out of V8

What keeps such a program in is the [sandbox](api.md#placement) of its process. It can still run machine code of its
own, use processor time and memory, and learn whether a process with a given number exists. On Linux each thread has
such a number too. So two worker processes that programs have broken out in can signal to each other: one starts and
ends threads, the other looks which numbers there are.

On macOS there is more:

- Two worker processes that programs have broken out in can pass each other bits, if both have the same file in memory,
  such as a library of the system: one waits at an address of it, and the other wakes it. macOS has no way to refuse
  that, the lock on Linux does. Neither process can read or change anything of the other by it.
- Such a program can learn how many groups of processes the system runs and how many processes are in each, by number
  and without names.

The other points in which macOS is weaker are under [macOS](api.md#macos).

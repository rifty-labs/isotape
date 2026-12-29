# Decisions

Only what is hard to undo. One paragraph: the decision, who made it, what it costs.

## 2026-12-23 The worker is its own process, written in Rust

User, after the prototype. The host talks to it over a pipe; nothing of V8 is loaded into
the host's process. Cost: no synchronous call into host JavaScript, no live references
between isolates, so isotape is not a drop-in `isolated-vm`.

## 2026-12-23 Fresh V8

User. isotape follows the newest `v8` crate. Cost: rifty's "as Node v24.16.0" no longer
holds for text that V8 itself produces (error messages, stack frames); rifty records the
differences.

## 2026-12-25 V8 is built by us, from sources that are not ours

User. The newest `v8` crate lacked fixes for dozens of published holes that the branch it came from already had, so
isotape builds V8 from that branch itself, on GitHub, with the rest of the crate as it is. This is not the fork that
`GOAL.md` excludes: V8's sources are those of V8 and Deno, compared by their hash, and a change of our own to them would need
a new decision. Cost: whoever uses isotape trusts our build of V8 and no longer that of Deno, so each build is made twice,
and its files are signed by GitHub and never changed; every batch of fixes is a build and a pull request; and between the end of one line of V8 and the first
crate with the next, seven weeks last time, there is still nothing newer to build.

## 2026-12-23 Placement is chosen by the consumer

User. Shared process, or a process per trust domain in an OS sandbox (default). Cost: the
default pays a process per tenant; spare isolates are not shared between tenants.

## 2026-12-24 What V8 compiled is kept in the process that compiled it, and nowhere else

Manager and author. A worker keeps the compiled form of a program that comes again (V8 calls it a
code cache). V8 trusts such bytes: of the text it compares little more than the length, and forged ones
can make it do anything. So a form hangs on the text object it was made from and is never looked up;
it belongs to one tenant, and is never sent, stored or shared. It does come from a process that ran
guest code, but whoever could forge it has broken V8 there already and has every later run in that
process anyway. V8 cannot be stopped while it writes a form, so one is made only if the heap it is
written from is small; no other number we tried bounds the time and memory for every text. Cost: each process
compiles for itself, twice, a form is lost with its process, and a program with a large heap has none.

## 2026-12-23 What V8 takes from `malloc` is counted, through a hook in V8's own archive

Manager. One function of 20 KB can make V8's compilers take gigabytes that no limit of V8 counts, so
isotape counts every program's share where the memory is asked for. The prebuilt V8 with pointer
compression brings its own `malloc`, PartitionAlloc, with a hook. Cost: each allocation on a program's
thread passes through isotape; a program far past the bound takes its process with it, because V8 cannot
be refused memory; and with a V8 that has no hook no program runs, so linux-arm64 and Alpine need another
way to count first.

## 2026-12-23 WebAssembly is compiled on the program's thread, and a program has a number of modules

Manager. V8 would check, compile and optimize modules on threads of its own, where nobody is charged for
gigabytes of memory, so it does not; and it keeps the types of all modules for the whole process and ends it
when there are two million. So one gate in front of `WebAssembly.Module` looks at each module first, a program can
make 256 modules, 16,384 instances and about 26,000 types, and a process in which many types were defined is
replaced. The number of instances is there because V8 looks after each of them in every garbage collection:
with 140,000 in a full heap a program did not stop in time, and its process was lost. All instances of a program together
can have 65,536 imports, because V8 also keeps a note for each kind of imported function in one list for the whole process, which it copies
to make it longer: so that copy takes 128 MiB at the most, and a program always has room for it. And all its modules together can have 1,310,720
functions, twice what the largest module we know has, because V8 has one table for them that cannot grow. V8 can have
more places open than programs have, and once it makes a module or an instance nobody can stop it. So isotape reads from V8 how much is
open, adds the most that all can still open that are being made, and refuses what might not fit. For an instance that is one piece of
the table for each import, so one instance can have only 1,500. A module opens more than it needs only for the full collections that fall
into it, whoever's they are. How many come nobody knows before, so each collection counts for itself, and waits for the modules that are being made
if there is no room for it. When one is refused, or V8 has far more open than programs need, the
process is replaced. That number
is in the middle of an object of V8's, so it has to be looked up again for each version. V8 also does not collect
machine code: doing so, it charged one program for what another caused, and split memory into more pieces than
Linux allows. So what it makes for calls to JavaScript stays, and 64 MiB of it replace a process too, as do 256 MiB of
working memory that programs left when they ended; from 320 on nothing begins in it any more. Cost: a program waits
while its WebAssembly is compiled; a named error for the rare program that needs more; and with each new V8 the
ways to its compiler have to be looked through again.

## 2026-12-26 V8 compiles hot functions on the program's own thread

Manager and author (#403, #15). On V8's compiler threads most allocations cannot be refused: if the heap is full, V8 ends the
process, and nothing in V8 bounds what one job takes. TurboFan's queue and threads belong to the whole process, so one tenant could
keep the others in slow code. And that time would be in nobody's `cpuMs`. Cost: a program waits for its compiler, about 2 ms of 9 in
our example where processors are idle. To be looked at again if V8 lets such a job fail on any allocation and shares the queue fairly
between isolates.

## 2026-12-23 On macOS the sandbox is `sandbox_init` with a profile of our own

Manager, on a proposal with probes on macOS 15, 26 and 27. Apple calls the function deprecated, does not
document the language of the profile and does not support custom ones. Chromium, WebKit and Firefox stand on
the same mechanism, and nothing else lets a process that is not an app lock itself: the alternative is no OS
sandbox on macOS. Cost: a new macOS may break it. So it is tried out, see "On macOS a process of its own" below, and isotape
refuses to run, by name, if it does not work. A break in any other rule only our tests on that version show, so each new macOS needs a
run of them. It cannot run inside another sandbox. macOS 15.8 is the oldest version it accepts.

## 2026-12-24 A small process starts the workers

Manager, on measurements of issue 67. While a process starts another, the system copies the tables
of its memory, and Node's event loop stands still for that: the larger the service, the longer. So
each `Isotape` has a starter, a mode of `isotape-worker`, which hands the pipes of each worker to
the service. It is the parent of all workers, so they all end with it. A native addon for Node would
do the same without a process of its own, but would put code of ours that can crash into the
service, and need a build for each version of Node. Cost: one more small process for each `Isotape`;
one crash that ends all its workers, where `spawn` had none; and a dependence on how Node passes a
socket between processes, which it documents for two Node processes only.

Its lock names what is refused, where that of a worker names what is allowed. Whatever a process
starts under seccomp inherits the filter, and a list of what is allowed would have to hold all that
the kernel, the loader and the C library of any machine do while a program starts: one call more,
and no worker starts there. Refused are the calls for the network, for changing files
by name, for tracing and signalling other processes, for namespaces, mounts and other users, and
those by which root changes the machine; docs/protocol.md has the list, and what is known to stay open. Cost: a call that a later
kernel adds is allowed until somebody adds it here, and each system call of a worker goes through
both lists. No guest and no byte of one is ever under this list alone: a worker reads nothing before
its own is on.

## 2026-12-24 On macOS the starter has no lock, and looks at the memory of its workers

A sandbox there is inherited and cannot be put on twice, so a locked starter could start no worker that
locks itself. It runs without one: it reads orders of the service, and nothing of a guest. Neither does the kernel
end its children with it, so a worker that was taken over outlives a starter that is killed. `ptrace` would tie the
two, but a traced worker stops at every signal until the starter lets it go on, crash reports and debuggers change,
and the starter would hold a right over the guests' memory. Whether that is worth it is open until it is tried on a
real Mac. Memory: no limit set ahead works, so the starter looks, and kills above half of the machine's memory, but only
while the system reports that it is short of it. Both numbers macOS gives for a process count shared bytes again for each
run that reads them, so without the second condition honest runs would end their worker. The price: they still can
while the machine is full, and one tenant whose runs may take half of it can bring that about for all in its process.
This is a backstop against a worker that was taken over, and not against one that hides memory, which takes one call:
neither number has pages that a process holds and has made inaccessible (#101). A lack of memory alone ends nobody: that
would end every tenant's worker because something else is hungry. The limit for users to plan with is one the worker
keeps itself (#57). It is to stay below this one where the machine has enough memory; `docs/api.md` says how much that is.

## 2026-12-24 A whole process may take what the documented table adds up to, and nothing is explained away

The worker asks the system what it has, and stops programs when that is more than the table under "Memory to plan for" in `docs/api.md` adds up to
for the runs that are there now, and what the service has given. A fixed number for all was tried first, and is wrong: twenty honest caches that had become small left 2 GiB
between their blocks. Then we took off what we could explain: open heaps, blocks that threads keep, the most that all buffers came to at one time. Each of these was
a figure that a hostile program could raise without having the memory, and so make room for gaps. The price of the plain sum: one hostile program alone can take the 2.0 GiB
that the docs state, and the last of twenty runs can be ended when its neighbours leave a great many tiny buffers behind. Nobody is accused of
a gap. Programs share the pages of `malloc`: one takes and lets go, another keeps a block between, and neither may know. Five ways to say whose a gap is were tried (by the size
of the blocks, by the most a program ever had, by place, by a sample of small blocks, by who was there before), and each had a case in which an honest tenant paid for
a hostile one. So where tenants share a process, all its runs end past the bound, and each tenant that ever had a run in it gets processes of its own for a while, because whoever filled it may be gone: whoever does it again harms only
itself and is known. A process near its bound takes no more runs. The price: a hostile tenant can end the runs of the others in its process once, and under new names again and again.
It costs no run a wait for a process, because processes for one run hold no place in `maxProcesses`. Where all programs are of one tenant, they go one by one, by a plain count of what each has let go. That a locked worker may ask costs one descriptor on Linux,
of its own `/proc/self/status`, opened before the lock, and `pread64` for that alone. On macOS a process may ask for its own footprint (#57).

## 2026-12-25 On macOS a process of its own shows that the sandbox works

Manager, on probes on GitHub's Macs. A forbidden call now ends a worker by SIGKILL, as the kernel sends it, and no longer by SIGSYS,
which our own handler turned into a line with the name of the call. A process can neither handle nor block SIGKILL. Cost: the name of the call is only in the log of macOS, which
only an administrator reads. And a worker can no longer try out in itself whether the signal comes. So a checker does, once for each
starter and before a worker is used: it starts three processes that lock themselves as workers do, each does one forbidden thing, and
each has to be ended for it. If that is not shown, for whatever reason, there is no worker. It is not the starter itself: to keep macOS from writing three crash reports at
each start, somebody has to hold a right by which the kernel tells of the ends of processes, and no process that lives while programs
run should have one. Cost: four short processes more at the first start.

## 2026-12-24 In `'shared-process'` there are as many processes as the heaps of the runs need

Manager, on a proposal with a model of the line (#177). All heaps of a process share 4 GiB, so with one process for all, two runs of
one tenant could keep every run of its neighbours waiting, again and again and within its limits. Now a run without room
gets a further process, up to `maxProcesses`, and with the default options nobody waits for heap. Cost: more memory than one
process. All programs together stay within the bound of the default placement, and one tenant can hold more at a time than there,
where its runs share one process; and a hostile tenant can wear out each process it
has had runs in, not only one. Whoever wants one process sets `maxProcesses: 1`. For all who set it below `maxRuns`, one tenant's runs
take at most half of the heap, also when it is alone, and a large run gets a process kept for it once `maxRuns` others have gone past.
Holding everybody back for a large run, as before, was one tenant's way to stop all others; never holding anybody back would
let small runs keep a large one waiting for ever.

## 2026-12-24 Long bytes go to a worker by a file in memory, and are copied out of it

Manager, on measurements of issue 120. Through the pipe the system copies them twice, 64 KiB at a time, with
the service's event loop in between. A file in `/dev/shm` takes them in one write, and the worker copies them out on
the thread of the run. It has no name, belongs to one worker for the whole life of that, and no worker can write to it. Cost: up
to 256 MiB of memory, or an eighth of what there is, that stays with the workers; other processes of the same user can open it through
`/proc`, which they cannot with a pipe; a worker that was taken over can read the inputs of earlier runs in it; and
without room, as with Docker's 64 MiB, bytes go by the pipe as before. macOS has no such files and keeps the pipe.
The file never gets shorter while its worker lives: a thread that is late would end the process, and the runs of others with
it. And a place in it is used again only when no thread reads there any more, so the bytes of a program that does not stop
stay until its thread is back or its process has ended. To give programs the file itself and copy nothing is a step of its own.

## 2026-12-24 The worker says "no room" and never lets a run wait for a program that goes on

Manager, with the same proposal (#161). V8 counts bytes and not addresses, so a program can hold twice its share of the 4 GiB within its limits, and nearly all of it with arrays that it has made shorter, and the
service cannot know. Runs used to wait in the worker for such a neighbour, one after the other, each for as long as those before
it. Only the service knows of other processes, so the worker now hands the run back, and it goes on in another one. Refusing the
neighbour its extra addresses instead would end honest programs with `memory` that have the process nearly to themselves. That a process
had no room is only a hint for the service: nobody tells it when the program needs the room no more, so a run that can go
nowhere else asks there again and never waits. Cost: for a run that meets such neighbours up to two vain ways and the start of
up to two processes, and one more outcome in the protocol. For pages that V8 frees late a run still waits a quarter of a second, a
guess: our tests count how often that was not enough (`waits_in_vain`), and a service does not see it.

## 2026-12-24 Of the idle processes the one unused for longest is ended, and the spare one stands beside `maxProcesses`

Manager and author (#140). With more active tenants than `maxProcesses`, a tenant's run often finds that its process was ended for
another. A model with the pool's own code, 64 places and 16 callers, counted the starts for 1,000 runs. Tenants in a strict turn are
the worst case for "unused for longest": 452 with 65 tenants, 1,000 with 80. A random idle one would make that 36 and 433. But where tenants
come at random both cost the same (192 and 197 with 80), and where 64 at a time come for some 20 runs and go, random costs 184 and not 102.
"Used last" is best in a strict turn, and lets a tenant choose whom it drives out: it asks for a process right after that one's
run. So the rule stays, and more places are what helps. The spare process had one of the places, so there was none when all were
taken, which is when it is needed. Now it stands beside them. Cost: one more idle process, also with `maxProcesses: 1`, unless
`keepReady` is `'nothing'`; and it hides the wait for a start and saves none.

## 2026-12-24 The default of `maxProcesses` goes by memory

User, 2026-12-24 (#140). One place for each 256 MiB of the machine, or of the container's limit if that is lower, at least 64 and at
most 256. More places are what helps a service with more active tenants than places, and a fixed 64 left most of a large machine
unused. If the memory cannot be read it is 64, as before. Price: the default differs between machines, so a service can start more processes in
production than where it was tried, and hostile programs that do not stop can take up to four times as much on a large machine: 2,048 of them and
not 512. What idle processes keep can be four times as much too: heaps of programs that have ended. Source texts in the heap of the
service cannot: all processes share an eighth of that heap (#345). `isotape.counts()` tells a service whether its number is too small.

## 2026-12-26 On macOS the starter makes the rules of the sandbox once

On measurements of issue 403. `sandbox_init` turns the text of the profile into what the kernel takes, and puts that on.
The first part takes 7 to 11 ms on GitHub's machines, whatever the text, and the second less than 0.1 ms. Three trials
and every worker paid for the first. So the starter makes the rules once, by `sandbox_compile_string`, and each process
puts them on by `sandbox_apply`. Chromium does the same. Both functions are even less official than `sandbox_init`,
which is declared in a header. So they are looked up when they are needed: if one is not there or makes nothing, each
process calls `sandbox_init` as before, with the same rules. If the second does not work in a worker, that is an error
by name. The trials put on the very bytes that the workers get, so the proof is about these. Never ship the bytes or
keep them in a file: they differ between versions of macOS, and whoever could write there would make the rules.

## 2026-12-28 The time past the bound of a process comes back

Manager, on a probe by the author. A process may be past its bound for 12 seconds while programs in it are ending, and
used-up time comes back four times as slowly as it went. So a tenant that stays within the bound for four fifths of the
time can be past it for the rest, again and again. The simpler rule was tried: the time counts for the life of the
process, and when it is used up the process takes no more runs. That closes the gap in one process, and ends an honest
program: a cache with gaps between its blocks that fits while another run is there, because each run raises the bound.
On a real worker with a low bound it went on through all 52 rounds with today's rule. With the other one the process
took no more runs after 50 rounds, so the bound stayed low, and the cache ended with `process-memory`. Giving those that
stay the 12 seconds once more changes nothing, for nobody is about to give back memory. The gap and this cache are the
same rhythm, so no rule that only counts time can tell them apart. The price: the gap stays, and docs/memory.md names
it. A new process would open it again anyway, so what bounds a tenant over several is the limit around the service. A
test in `process.rs` has the cache.

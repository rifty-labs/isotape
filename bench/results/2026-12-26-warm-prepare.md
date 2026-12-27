# Overlapping calls of `prepare` with the file already there

One pool on Linux x64, Node 24.16.0, the same release worker (V8 15.8.62.113-rusty) and machine on both sides.
The setup leaves 750,000 numbers and prints one line. Its file was 6,409,128 bytes. These are counts only.

| Calls together | Pieces read before → after | Bytes read before → after | State buffers before → after | Bytes held before → after | Distinct outputs on both sides |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 7 → 7 | 6,409,128 → 6,409,128 | 1 → 1 | 6,409,128 → 6,409,128 | 1 |
| 16 | 112 → 7 | 102,546,048 → 6,409,128 | 16 → 1 | 102,546,048 → 6,409,128 | 16 |
| 32 | 224 → 7 | 205,092,096 → 6,409,128 | 32 → 1 | 205,092,096 → 6,409,128 | 32 |

The probe counts reads of the state file and sums the sizes of distinct backing buffers while all the
environments are live. It releases all but one and checks a run with the last. The number of reads depends on how
many calls overlap. The file size depends on the worker and the file system.

Each caller joining a read checks the current file with one `lstat` so it can notice a replacement by
another pool. The probe counted 0, 15 and 31 such checks respectively, up from zero. If the identity has changed, the callers can share a second read. In a probe where
31 joined after the first reader updated the file times, the 32 callers used 61 metadata checks and
14 pieces in two buffers. After another identity change a caller reads independently. A shared read
that fails can also check for the file and retry once. The original read checks its open handle as before, now with full-size file numbers.
Each pool with a cache has two maps instead of one. One tracks pending setups by resolved file
path, the other worker identities. Each pending file has a record for its calls and a record for
its reads. The latter holds the active read and replaces the separate map of reads on `937059eb`.
When a setup finishes while other calls are still active, the next reads get a fresh record.
A check for a repair during the directory scan also uses a separate record. Each read adds a record
and promises for recovery and cleanup. Each hit gets a shallow copy of the output.
The file tracks saved or recovered states separately from completed setups.
A failed write prompts one fresh check for another pool's file. Repeated failed
writes by the same worker do not each make that caller read the damaged file again.
Only if several setups overlap does the pool allocate a set to track the earlier ones until they end.
After two checks of a damaged file, each further failed write that overlaps the lookup can cost
a metadata check. The caller reads a replacement in full, including one left by another pool.
When the second write failed during the second read, a two-pool probe counted four starts and
the next cache hit returned the other pool’s saved output. The same held for an I/O error during that read.
Only a state accepted for the requested key and build has its eviction time updated. With three
overlapping failed writes, a late caller opened a 6.4 MB state from an older build twice and read
14 pieces, down from four opens and 28 pieces before this correction. An intact file under the
wrong key gave the same counts.

When the cache link switched directories during a write, one call in each directory
took two setups and left one file in each, as on main. On `cb038e1c`, the second call
used the first directory’s result and left the second directory empty. The next call
had to run setup again. With eight calls in the second directory, main took nine
setups in total and this revision took two. A new link to the same directory still
took only one setup on both versions. The lookup uses the path already built for
the read. It needs no extra file check or map.

A changed worker is checked after closing the state file. With one file descriptor free and an
identical worker installed at a new inode, the hit succeeded. Each independent read before the first hash finishes
can reopen the state once to check its identity and update its eviction time. Four staggered
reads took eight opens and one hash. Callers sharing a read wait for the same update.
For 32 sequential hits after a move, the state took 33 opens and 33 handle checks, up from 32 of
each. Both versions read the state 32 times and the program once. When checking the worker failed
for one caller, the other caller could still use the shared state. The two callers together took
two state opens, down from three before this correction.

Callers that saw the same worker share a record of its identity and, when needed, its hash.
A delayed caller can use a check that finished while it waited. Moving an identical worker twice
during four hits took two program opens, down from five and one extra setup on `db473078`.
A worker metadata check can finish before a move but return after another
caller has checked the replacement. With byte-identical copies, two calls
then gave different outputs on main and on `95feaf91`. The pair opened the
program three times, and the next hit opened it again. With the fix all three
got the original output and opened the program once in total. This also held
when a third caller verified the first copy during the delay. With a different
build, the earlier caller kept the original output and the new build ran setup.

In a fresh pool, the first two checks saw different copies of the worker.
When the older check arrived last on `552a3a1a`, the next hit opened the
program a second time. Replacing the program again during that hit gave
three opens in total and another setup. Main and this revision used one
program open and no new setup in either order. Both checks and the next hit
took three worker metadata calls in total. Switching back to the first
worker during another pair of checks also preserved the verified builds.

In another probe three prepares overlapped, but their worker checks ran
one at a time. They saw a copy, the original worker, then the same copy
again. The last caller waited for the first two to finish. On `121f8644`
the program opened twice. Switching back to the original before releasing
the last caller took three opens and an extra setup with a different result.
Main and this revision used one program open and no setup in either order.
Installing a different build at that point still let the next call prepare
its own state. With two hashes finishing out of order, both main and this
revision kept the newer check. Three calls took two program opens.

Even without overlap, five hits alternating between a copy and the original
worker opened the program three times on `121f8644` and once on both main
and this revision. A hit on the original needs no hash and leaves the copy’s
verified hash available. Installing another copy during the third hit still
gave the saved result without another setup.

The cache keeps a map of worker identities. Each prepare looks up one record
and counts itself until it finishes. A new identity takes one record.
Each worker lookup increments one counter. Each record stores the order of
the last request that needed its hash, including a caller that joined an
unfinished hash or used a completed one. The cache keeps a reference to
the most recently requested verified record. After the first setup, 32
warm calls with the same worker added no worker records. A name check
still in progress delays removal of unused records. With 12 worker replacements and a delayed worker check, the map
grew to 13 entries. With a state file held open instead it peaked at three.
Both fell to one entry after the last call. Removing unused entries scans
the map only when it has more than one entry. This adds no file operations.

Switching from one copy of the program to another and back took three
program opens on main and two here. That held both when the first hash was
still running and when a different state read held the first record open.
Switching back to the original program during the next hit kept the saved
output on both versions. On `85718936`, each case took four opens and ran
setup again. When the older state read finished last without a switch back,
the newer verification still held here, with two opens and no extra setup.

An earlier check can see one worker and open another. If the hash fails while
at least two callers are using that worker record, they check the worker path
once more and retry the hash once if the identity still matches. All callers,
including the first, get the same result. Each hash operation has one promise
for this decision. Joining it creates no separate retry promise. Reads keep
a reference to the 32-byte digest already computed when checking the file.
Only a failed worker check creates a weak map for the reads and a set for
that worker. The set remembers each rejected digest as 64 hexadecimal
characters. Recording and comparing these values needs no state copy or
extra file hash. Older callers keep their checks until they finish. Later
reads after a setup start with none. Ordinary warm hits do not use this map
or convert digests to strings.

Another pool can replace the file during a worker check. With two callers for
each of eight versions and two failed worker opens, the 16 callers got eight
different outputs on `937059eb`. Here all 16 got the single repair and the
next call got the same output. Counting the next hit, local state opens fell
from 17 to 10, with three worker opens and one local write on both sides.
With two and four versions, opens fell from five to four and nine to six.

With eight calls for one saved file, the first worker open saw a different
program. Main ran one new setup. On `b940310b`, one caller ran setup and
overwrote the file while seven got the old result. Here all eight got the
saved result and the next call did too. The same held when the first open
failed because the program was missing. Both cases took two worker opens on
all three revisions. Here there were nine worker metadata checks and no writes,
including when the other seven callers finished checking the state file late.
When both opens failed, the eight callers got the same new result after one
setup and one write. The group made three worker open attempts and ten worker
metadata checks. Delaying the other checks gave the same results with two or
32 callers, with one setup and one write per group.

A second read can begin before the first worker check has finished. After
two failed opens, seven of eight callers got the old result on `a60e1151`.
Here all eight got the repair, including when another pool touched the file
or the other callers could not check its name. Each case took one write and
three worker opens. Including the next hit, state opens rose from three to
four for staggered reads, four to five with a touch and nine to ten after
a denied check. The extra open reads the repair. When another pool actually
replaced the file during the write, the seven callers got that pool's new
result on both versions.

A read can hold the old file open until the repair has checked the worker.
In a 1,000,000-byte cache with two states of about 409,000 bytes each,
`8d90770f` updated the old file’s eviction time once even though it rejected
that read. Writing the repair then evicted the newer state. Here the rejected
read made no update and the newer state was still a hit. Both versions made
three state opens and three worker opens for the two callers. Including the
next call for the newer state, writes fell from two to one.

When a different worker identity matches by build, a read checks for an
earlier rejection before updating the time. If the check failed for those
bytes, the caller that accepts them handles the update. Ordinary hits on
the original worker skip this lookup. In a separate check with eight calls,
the second read finished after the write. A successful write took four state
opens and two time updates, up from three and one on `937059eb`. Reads
that started on opposite sides of a completed setup can now open the file
separately. If the write failed, using the surviving state took three opens
instead of four, with one update on both sides. The next hit still updated
the time with a single open.

With eight callers returning to eight different saved setups, `cb038e1c`
overwrote all eight. Main and this revision kept all eight. The whole group,
including the two earlier callers, ran nine setups on `cb038e1c`, one on main
and none here. Worker metadata checks totalled 19, 11 and 11 respectively.
All three opened the program three times. A read error during the first check
gave the same counts. Cancelling the eight callers before the first check
ended left all eight files intact and started no setups. A caller returning
with a new setup also saved its file for the next start.

A caller keeps the build it already verified. When another worker replaced a moved worker during
a hit, that hit kept the saved output and the program took one open instead of four. A worker
read error followed by an error reading the repaired state took one setup for four callers,
down from four. The worker error leaves the retry of the state read available.

With an unreadable state, 32 callers arrived one at a time while the first
setup was saving the repair. The next two opens of the repair were denied
before read access returned. Main ran three setups and made 63 state open
attempts. On `65136b48` the callers shared the two denied attempts but
ran 32 setups and wrote 32 files. Here they use one setup and one write.
Both PR revisions took 34 attempts. With 128 callers, setups and writes
fell from 128 to one in the same 130 attempts. Each caller got its own
output object and the next hit ran no setup. The single waiter in a two-caller
control had nobody to share the retry with and still ran its own setup.

When directory permissions also prevented checking the old file, the 32
callers ran 32 setups on `6a0ddf2b` and one here. Both made 34 open attempts.
With eight staggered callers and a 700,000-byte cache, another key evicted
the repair before it could be opened. Setups fell from eight to one with
ten attempts on both versions. Denying the first open before eviction added
one attempt on each version. Main ran eight setups in 15 attempts in both cases.

With no old file, the first caller saw a miss. The others ran out of file
descriptors on separate opens, then the first two opens of the saved file
also failed. The callers now get a last attempt that they can share.

| Callers | Main, setups / opens | `6a0ddf2b`, setups / opens | Here, setups / opens |
| ---: | ---: | ---: | ---: |
| 16 | 3 / 31 | 16 / 18 | 1 / 19 |
| 32 | 3 / 63 | 32 / 34 | 1 / 35 |

For 16 callers and three immediate denials on the saved file, one caller
failed independently on its last attempt. The group ran two setups in 20
attempts, versus four in 31 on main. Delaying the third denial until the
waiters shared that attempt left one setup in 19 attempts. If every open
failed immediately, including the first, each caller still ran setup.
That cost 33 attempts here versus 31 on main and 18 on `6a0ddf2b`.
This extra attempt only applies to recovery. It can add a read record and
its promises per independent attempt. It adds no work to ordinary warm hits.

With an unreadable state and one transient failure opening its replacement, eight callers got one
setup and one output, down from eight of each on `db473078`. That took four state opens instead
of three when the calls shared the old read, and ten instead of nine when they arrived separately.
For each group the extra open was one retry of the replacement. With a link at the state path
and one failure opening the replacement, eight callers also shared one setup and one output.
This took three open attempts, up from two on `781c0f22`, which ran eight setups. The link
was never followed. With all state opens failing even before a file exists, six synchronized
callers still made only two attempts in total.

After the pool saves a file, even one waiting caller can retry a failed read once. With two
callers, a link and one error opening the replacement, there was one setup and one output
instead of two of each on both main and `a97af405`. This took three opens, up from two on
`a97af405`. With eight callers and a truncated state, delaying six metadata checks left one
caller to read the repair. Again one extra open (four instead of three) avoided a second setup.
The retry after a successful write needs no extra metadata check.

With four cold calls and two successive changes to the eviction time, the last caller had
to read the saved file independently. When that open failed, the group made five open
attempts and ran one setup, versus four attempts and two setups on `1bbb1c43`. Both made
six metadata checks. When the retry also failed, the same five attempts left one setup. The last caller
used the result of the local write.

With two warm calls, the second caller joined just after the first updated the eviction time.
One error opening the file again took three open attempts and no setup, versus two attempts
and one setup on `a301d57b`. Both callers got the saved output. The same held when the
second caller could not check the file name. A second error still stopped at three attempts
and the last caller ran its own setup.

Two failed opens can overlap two failed writes. Before trying an unreadable file again,
the caller checks its identity so it can notice a replacement during the open. In a two-pool
probe with real permission errors, the late caller and the next hit used the other pool’s
repair. This took eight state open attempts, five name checks and three attempts to write,
versus seven, zero and four on `cc6ca0cd`, which overwrote that repair. With no replacement
the probe still took six opens in total and added five name checks. In a separate test with
three failed writes, the late caller tried the unchanged file twice, down from three times.

When an unreadable state disappeared after seven callers had seen it, a transient error
opening its replacement took four opens and one setup for all eight callers. On `66c8a037`
two opens led to eight setups with distinct outputs. Both runs made 13 name checks.

The pool remembers the file that prompted setup. If the setup had no handle after an open
error, an arriving caller checks the name before opening it. With a failed local write and one
failed open of another pool’s repair, six opens and two setups kept that repair. On `66c8a037`
five opens and three setups overwrote it. Starting with an empty directory took no name checks
on either revision. With an unreadable file it took two, up from one.

When the other pool saved its repair before the old open error arrived, `b29ed602` still
overwrote it. Delivering the local write failure before or after that error took one or two
name checks respectively. Both orders now take two checks and keep the repair, even with
the first check delayed. Eight callers arriving during setup with an empty directory still
used two opens and 14 name checks on both revisions.

With two callers sharing an open error, a failed local write and a transient error reading
a second pool’s repair, the waiter and the next hit kept the repair. This took six opens,
three name checks and two setups, versus five, two and three on `326f5db6`. Without a repair,
the same probe took four opens and two setups on both versions, with one extra name check.

When the state disappeared before any of seven joiners checked the name, the group made
two open attempts and 14 name checks. On `326f5db6`, a second open error led to eight setups.
Now the group uses one. If other calls for the key are still in progress when the
pool saves a file, it keeps a reference to the private state bytes with a copy of the
output fields and the number of calls in progress. A later write replaces that record.
The last of those calls to finish releases it. New arrivals cannot use it or keep it
alive. A single call needs no such record. This handoff copies no state bytes.

The record also keeps the build hash already computed for the file. If only the worker’s
location changed, callers can check that hash after a failed read. With a byte-identical
copy installed during a write, seven later callers saw no file and then two denied opens.
On `081a4238`, the eight callers started two setups in eleven opens. They now start
one setup in ten opens. Both runs hashed the original program and the copy once each.
A different build still needs its own setup. When another write finished during the
hash, all seven callers got the newer result. Cancellation during the hash ended all seven.

An earlier caller can finish checking a hit after another copy of the worker
has saved a repair. On `044172c5` that caller returned the old output even
when both programs were identical. Here a hit that overlaps a completed
local write compares the build in the checked file with the saved build.
If they match and the repair is still there, it takes the saved result with its own copy of the output.
There is no extra hash, open or copy of the state. With two callers, one
failed program read and the next hit, both revisions made three state opens,
two worker opens and one write. With three callers and two failed program
opens, both made four state opens, three worker opens and one write.
After an actual upgrade the earlier caller still got its original state
in both cases. Removing the repair before the delayed caller resumed left
it with its verified state. The next call had to run setup. Cancelling the delayed
caller still gave `ISOTAPE_CLOSED` and the next call used the repair.

A replacement read can open another service's file after the local write.
On `834faaf4` the successful read returned the older local result. Here
the caller gets the newer file in all three cases tested. Including the next
hit, the joining caller and the queued open took three local state opens
each, and the retry took four. Each case had two writes, one per service,
on both revisions.

On `f8c4b89d`, the local rename could finish before another service
replaced the file, but report success after a reader opened the newer file.
The reader got the older result. The same happened if a directory scan
recovered one version while a reader opened the next.

Here the pool checks the saved file's identity before using a repair in
place of a verified hit. Both readers got the newer file, including when
a third version appeared or the file was removed before the reader finished.
The queued open, joining caller and retry above took one, two and two local
name checks respectively, up from zero, one and one on `834faaf4`.
Warm and cold counts stayed the same. A hit keeps its existing file metadata
until the lookup finishes. A recovery scan records the path, device, inode
and creation time of a file it accepts. A normal write already has that record.
The read no longer looks up the pending file to track writes during the open.
If the name check fails with an I/O error, the link count helps choose
between otherwise valid states. A delayed handle for an unlinked old file
still gave the repair. A queued open of the newer file still gave that file.

A second local repair can finish during the name check. On `647d5bb7`
a delayed reader returned the original output even when the check saw
the second repair. With two read errors and two writes, the delayed caller
and the next hit now both get the second repair. This also held when the
file system checked the name before the second write but reported it later.
Both cases took three name checks, up from two. If both writes finished
before the check, the count stayed at two. The caller checks the name at
most once more, then compares the latest saved build and file identity.
After a worker upgrade, eviction or replacement by a different pool,
the delayed reader still kept the state it verified.

A caller that saw a miss or shared a read failure still tries the saved file. If the
open attempts fail, it can use the result of a write that overlapped the call, provided
the worker and the latest write still match. Independent open errors alone do not
qualify. Each caller gets its own output.

With eight staggered cold calls and two permission errors opening the saved file,
`91c9b509` started eight setups. Now the callers use one. Both versions made ten open
attempts. When a previous worker saved a file while eight callers were already waiting
on a new build, two errors opening the new file took nine setups on `91c9b509`. Now
the group uses two, one for each build, in the same five open attempts. None of the
eight got the previous build’s result. With one error both versions ran just one setup
per build in both cases.

With eight callers, the first setup saved the file but the next two opens got permission
errors. The probe serialized opens after the write and restored read access after two
denials. Starting with no file, a truncated file or an unreadable file gave the same
result. Main started three setups in 15 open attempts. On `e987ab4c` the eight callers
started eight setups. Now they start one and get the same result in eight separate output
objects. On both PR revisions this took three opens in total with no file or a truncated
file and four with an unreadable file.

In a two-pool test a read failed on an old handle after a second pool saved a
replacement. A joining caller had already seen the replacement. The first attempt to
open it and the following name check failed. The first pool now uses the identity
from the old handle. Both callers got the replacement in three opens and two name
checks, without a write. On `018eb0a2`, with the first local write failing, two opens
and three checks led to two write attempts and the replacement was overwritten.
With a persistent denial the group made four opens, up from two, before the
first setup. When its write failed too, the group made seven opens in total,
up from five on `111f77f9`. The unchanged local file still took three. A failure
after the handle check adds one error object that carries the identity.
A successful read needs no new metadata call.

A joining caller can still know which file it saw when the group’s name check fails.
In a two-pool test the other pool saved a repair while the local write failed. With
one further permission error on the repair, the waiter and the next hit both used
the saved result. This took five opens, three name checks and two setups. On
`26ed23a7`, four opens, three checks and three setups overwrote the repair.
The same counts held when neither caller could check the name before the write.
With the repair arriving either during the failed retry check or after it, the
waiter and the next hit kept the repair in five opens and two setups. On
`018eb0a2` both orders took four opens and three setups and overwrote the repair.

A denied open can reach JavaScript after another pool has saved a new file.
The pool remembers the path, device, inode and creation time of its last successful
write, using the existing permission check on the handle with full-size numbers.
This costs one small record per write and one reference per read, with no extra
file operation. The record can avoid a retry on an unchanged file. It cannot
authorize a hit. When the creation time is unavailable or the pool does not
recognize the file, a failed metadata check can cost one more open.

When the file changed before the original denial arrived, the waiter and the
next hit used the repair in three local opens, three checks and one local write
attempt. On `d3ea5016` two opens, three checks and two local write attempts
overwrote it. The file system reused the inode in this probe. The creation times
differed. The same recovery also passed with a simulated missing creation time.

With a writable directory, the first pool on `111f77f9` overwrote the second
pool's repair after either a failed name check, a denied first open of the
replacement, or both. After a shared read error the directory scan before
writing now checks for a repair. It uses full-size numbers for the target
file's existing metadata check. In the three cases local opens went from
2, 3 and 3 to 3, 4 and 4. All took three name checks including the scan and
one local setup. Local replacements fell from one to zero. Both callers
and the next hit used the other pool's result.

The check can temporarily hold a second state buffer while the setup result
is still live. It can retry once on a file error. With persistent denial,
local opens went from five to three with a failed name check and from six
to four without it. A file from another build took four opens, up from three.
Both persistent denial and the different build still led to one local write.
[Backdating the file on macOS](https://nodejs.org/api/fs.html#stat-time-values)
can change the recorded creation time. The directory scan then checks the file
as a possible replacement. If both reads fail, the saved result records that
fact. A caller that shared the failed read on the same worker can take the
successful local setup without opening the file twice more. With eight callers,
the failed name check and failed retry cases took three and five opens instead
of five and seven. A later caller still checks the file. There is one new
boolean per saved result while calls overlap.

With eight equal calls in a fresh pool, a state file of mode 000 and a
directory of mode 500, opens rose from 15 on main to 19 here. Both ran
eight setups. Each failed writer checks for another service’s repair
before trying to replace the file. When the directory was writable, opens
fell from 15 to four with one setup on both versions. If the same pool had
saved the file and recognized it, both directory cases took three opens here.

The counts below for reads exclude the ordinary directory scan before writing.

A shared error can leave the file identity unknown. With eight callers, a denied open,
a denied name check and two denied opens on the repair, the group used one setup
instead of eight on `394e7aa8`. Both runs made three open attempts and 14 name checks.
With seven callers joining after the first reader updated the timestamp, a replacement
read and its retry both failed. Two more denied opens on the repair left one setup
instead of seven, with five opens and 18 checks in both runs. In a separate control,
16 independent open failures still led to 16 setups. Remembering the original group
through recovery uses its existing read record and adds no check on a warm hit.

With a link at the state path and two permission errors on the replacement, eight callers
ran three setups in 15 opens on main and eight setups in three opens on `081a4238`.
Counting the link as a shared miss gives one setup in three opens without following it.

When a new caller joined a failed retry after the local write, the two callers that
had waited for the write kept its result. The later caller had to run setup after
three open errors. This took three opens and four name checks in total. With two
errors the third open succeeded and all callers got the same result.

With eight callers and delayed missing-file checks that finished together after the write,
open attempts fell from four on `9d2a95cb` to two, name checks from 19 to 14 and setups
from two to one. Delaying just one caller until the others had finished took three opens
and one setup. If the file was missing and the local write failed too, the group made
two open attempts instead of three and 15 name checks instead of 14. There was no saved
result to share and all eight callers ran setup. With a repair by a second pool the same
group kept the repair in four opens, again with one extra name check.

When another key evicted a file before its waiters could open it, eight equal
calls ran eight setups on main and one here. The probe used a 700,000-byte
cache and a state file of about 409,110 bytes. Opening the first key took
15 attempts on main and three here. The eight callers got separate output
objects with the same text. A later call ran a fresh setup. With 32 callers
the setup count fell from 32 on `9e7c66a9` to one, with three opens on both.
The waiters use the same state reference as after a failed open. No additional
file check or state copy is needed.

Each caller still checks the directory and the worker. A warm hit starts no setup and sends no messages to V8.
If the header is large, each environment can still copy its state to let go of the header.
With eight callers and 512 KiB of setup output, opens fell from eight to one, but both
versions kept eight buffers totalling 3,270,144 bytes. With 16 characters of output the
same calls kept one buffer of 409,107 bytes, down from eight totalling 3,272,856 bytes.

To repeat from the repository root, use the same worker with the old and new TypeScript sources.

```sh
cargo build --release -p isotape-worker
before=$(mktemp -d)
git archive a8f09b30 packages/isotape | tar -x -C "$before"
mkdir "$before/bench"
cp bench/warm-prepare.ts "$before/bench/"
node "$before/bench/warm-prepare.ts" "$PWD/target/release/isotape-worker"
node bench/warm-prepare.ts "$PWD/target/release/isotape-worker"
```

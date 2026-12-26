# What each protection costs, 2026-12-26

isotape with one protection switched off, compared with isotape as it is. The switches were in a build made for this
and are not in isotape: it has no option that turns one of these off.

**None of this is a valid result of the harness.** The build was not isotape as it is on `main`, and on both platforms
starts in which something disturbed the machine were counted and kept.

- **macOS arm64:** Apple M2, on power. Commit `33f395ce`; figures with ³ are of `21c54a86`. In most scenarios no start
  or one or two of 12 were disturbed, but in the first run of an `Isotape` 9 of 12: there others took up to 0.4 of the 8
  processors, and the harness allows 0.25. In single starts of two other scenarios it was up to 0.9. The [valid
  measurement](2026-12-25-macos-arm64-73a85e5c.md) of the same machine says what isotape costs over bare V8.
- **Linux x64: a hint only.** Virtual machines of GitHub, with different processors for different scenarios. Three
  series, the last one of commit `33f395ce`. The figures are of the last; where the others say something else, the
  range is given or a note. In the first run of an `Isotape`, and where isolates are made one right after another, all 12
  starts were disturbed.
- Do not compare the two columns with each other: they are different machines.

"Not measurable" means that the difference is smaller than the distance between the starts. It does not mean that there
is no price. Percentages of `Intl`, `JSON` and WebAssembly are of one small call, made many times in a loop. Memory was
measured with `keepReady: 'nothing'`, so without an isolate made ahead.

| Protection | What it is for | Linux x64, a hint | macOS arm64 |
| --- | --- | --- | --- |
| The sandbox's lock on system calls | A program that has broken out of V8 cannot open files or connections or start programs | not measurable ⁴ | about 6.5 ms for each start of a worker process ¹ |
| Trying out that lock, [once for each `Isotape`](../../docs/api.md#versions-of-macos) | A macOS on which the lock does not hold is refused | there is none | 3.3 ms of the first run |
| Counting what V8 takes from `malloc` | A program that makes V8 take much [working memory](../../docs/memory.md#what-is-working-memory) is stopped | 3.5 ms for each start of a worker process; 0.32 MiB for an idle one; 0.05 MiB for a waiting program; `Intl` 4 %, WebAssembly 8 % | 1.2 ms for each start of a worker process ²; 0.04 ms for each new isolate ³; 0.75 MiB for an idle worker process; 0.19 MiB for a waiting program |
| Wrappers around `JSON` and WebAssembly | A loop over `JSON` can be stopped, and a WebAssembly module that is too large is refused before V8 starts on it | 0.16 to 0.3 ms for each new isolate ⁵; `JSON` 6 to 15 %, WebAssembly 3 to 4 %; 0.01 to 0.03 MiB for a waiting program | 0.09 ms for each new isolate ³ ⁵; 0.24 ms of the first run; `JSON` 7 % ³; 0.03 MiB for a waiting program ³ |
| The watchdog | Stops a program whose time is up or that holds too much memory outside the heap, and asks programs that hold much to collect their garbage | not measurable | 5.1 µs for a buffer of 1 MiB (17 %), many made in a row; else not measurable |
| Shares of the heap's address space | One program does not take the room that the others in its process need | not measurable | not measurable ⁶ |
| Counting pages of WebAssembly memory and resizable buffers | They count against the program's limit too | not measurable | not measurable ⁶ |
| Counting machine code | One program does not take all the room for compiled code | not measurable | not measurable ⁶ |
| Looks at the worker processes from outside | A last resort: a process that takes far too much of the machine is ended | not measurable | not measurable |
| [The bound on a whole process](../../docs/api.md#a-whole-process-has-a-bound) (#219) | All that the system says a process has is held against a bound, also what no other count sees | not measurable | not measurable |

| **All of them switched off** | Linux x64, a hint | macOS arm64 |
| --- | --- | --- |
| The first run of an `Isotape` | 4.9 of 17.9 ms (27 %) | 11.1 of 18.4 ms (61 %) |
| A new isolate, in isotape-core | 0.27 of 1.51 ms (18 %) | 0.10 of 0.58 ms (18 %) ³ |
| A small function, from Node | not measurable | not measurable |
| One call of a host function, from Node | 0.7 of 35 µs (2 %) in one of three series | 0.5 of 16.8 µs (3 %) |
| One `JSON.parse` and one `JSON.stringify` | 0.017 of 0.30 µs (6 %); in the others 11 and 15 % | 0.012 of 0.19 µs (6 %) |
| One `Intl.NumberFormat` | 0.5 of 13.6 µs (4 %) | not measurable |
| One small WebAssembly module | 1.1 of 9.2 µs (12 %) | 1.8 of 18.8 µs (10 %) |
| One buffer of 4 KiB, many made in a row | 0.3 of 2.9 µs (10 %); in the others 3 % and not measurable | not measurable |
| One buffer of 1 MiB, many made in a row | not measurable; in one of the others 2.5 of 43 µs (6 %) | 5.6 of 30.3 µs (18 %) |
| Memory of an idle worker process | 0.35 of 2.13 MiB (17 %) | 1.0 of 4.7 MiB (21 %) |
| Memory of a waiting program | 0.07 of 1.09 MiB (7 %) | 0.20 of 1.31 MiB (15 %) |

¹ The difference of two rows: 15.05 ms without the trying out, 8.57 ms without the lock and the trying out. A tenant
that finds a [process ready](../../docs/api.md#processes-and-keepready) does not wait for this. An idle worker process
took 0.27 MiB less without the lock in one series; in the other there was no difference that could be measured.

² Measured with the trying out switched off; in isotape-core of the earlier commit it was 1.1 ms. In the first run of an
`Isotape` only 0.15 ms of it shows: the two go on at the same time, and the trying out takes longer.

³ From the earlier commit, see above. Figures for each new isolate are of isotape-core on both platforms.

⁴ In one of three series a host call was 0.33 µs of 35 faster without it, a little more than the distance between the
starts. The other two did not show it.

⁵ With a [prepared environment](../../docs/api.md#prepared-environment) it was not measurable. Nor was it from Node in
runs of an `Isotape` that is already at work, where an isolate made ahead can hide it.

⁶ In isotape-core of the earlier commit the first run in a new process was 0.08 ms of 5.4 faster without each of these
three, a little more than the distance between the starts. From Node it did not show.

**What these figures cannot show.** They are medians. A rare delay, such as one program in thousands that waits while a
worker process is looked at, is not in them.

# Before and after the work on resource control, 2026-12-27

Between `00e906e3` (#424) and `53a0601a` (#484) isotape learned to count and bound far more of what programs take: #408
to #484. This says whether a service that uses the Node package pays for it.

**Nothing stood out as 10 % or more slower or larger, beyond the spread in all three series.** Some measurements are too
noisy to rule it out, shared bytes most of all. Three things became much faster.

Two things became a little slower. An empty WebAssembly module takes 4 to 5 % more on Linux, beyond the spread in every
series, and 3 to 7 % more on macOS. A small function that is new takes about 3 % more after a pause on macOS.

**None of this is a valid result of the harness.** It was measured with a script of its own, which notes the load and
does not refuse a busy machine. Why there is no valid one: [below](#no-valid-overhead-over-bare-v8).

- **How:** in each turn a new Node process with the commit before, one with the commit after, and one more with the
  commit before, in an order that changes. A series is 12 turns, for memory 5. Each turn gives a change in percent, and
  the change of a series is the median of them. The three changes in a row are of three series.
- **± is the spread:** how far the turns of a series lie from the change given, without the one that is furthest, and no
  less than the median change between the two runs of the commit before. The range is that of the three series.
- **macOS arm64:** Apple M2, on power, not used by anybody else, Node 24.18.0.
- **Linux x64: a hint only.** Virtual machines of GitHub with 4 processors, not the same one for all rows, Node 24.14.1.
- Do not compare the two platforms with each other: they are different machines.

## What a service notices

| | macOS arm64 | change in % | Linux x64, a hint | change in % |
| --- | --- | --- | --- | --- |
| One call of a host function, many one after another | 17.5 → 13.8 µs | **−21, −21, −21** ±1 to 2 | 53.8 → 40.8 µs | **−25, −24, −25** ±6 to 7 |
| One buffer of 1 MiB, many made in a row | 16.4 → 7.1 µs | **−56, −56, −57** ±2 to 3 | 58.4 → 27.2 µs | **−52, −54, −52** ±7 to 10 |
| A request of the service that takes it 5 ms, beside 30 programs sent to compute, with room for 20 at a time ⁴ | not measured | | 25 → 10 ms | **−58, −62, −59** ±10 to 16 |
| First run of an `Isotape` | 11.74 → 11.79 ms | +0.5, +0.3, +0.7 ±1 | 17.4 → 17.6 ms | +1.5, +1.2, +0.8 ±3 to 6 |
| First run of a new tenant, no process ready | 5.30 → 5.34 ms | +0.9, +1.0, +1.2 ±1 | 11.5 → 11.7 ms | −0.6, +1.9, +0.5 ±6 to 7 |
| The same, a process ready | 1.23 → 1.24 ms | +1.6, +0.7, −0.1 ±13 to 14 | 1.37 → 1.38 ms | +3.4, +0.4, +0.9 ±10 to 17 |
| A small function that is new, after a pause | 1.40 → 1.46 ms | +3.4, +2.7, +2.6 ¹ | 0.88 → 0.89 ms | +2.9, +0.2, +1.2 ±6 to 13 |
| 64 runs of it at once, until the last result | 10.3 → 10.3 ms | +1.1, −0.2, +0.7 ±2 to 4 | 38.1 → 38.6 ms | +0.7, +0.6, −0.7 ±4 to 7 |
| A program that computes for 7 ms | 8.31 → 8.31 ms | −0.1, +0.3, −0.7 ±1 to 2 | 13.1 → 13.0 ms | −0.7, −0.3, −1.3 ±3 to 6 |
| 3000 objects as input and back | 7.29 → 7.30 ms | +0.1, −0.2, +0.4 ±1 to 2 | 11.6 → 11.6 ms | +2.4, −1.4, +1.2 ±8 to 9 |
| One empty WebAssembly module, 200 in a run | 16.7 → 17.5 µs | +4.8, +3.1, +7.1 ±4 to 6 ² | 9.0 → 9.3 µs | +4.8, +4.2, +4.7 ±3 |
| One WebAssembly module of 1000 functions | 0.112 → 0.112 ms | +0.6, +0.7, +0.3 ±1 to 3 | 0.159 → 0.160 ms | +0.1, +0.7, +0.9 ±2 |
| Memory of an idle worker process ³ | 4.58 → 4.67 MiB | +1.7, +2.8, +1.7 ±1 to 3 | 2.15 → 2.18 MiB | −0.4, +4.4, +3.5 ±2 to 5 |
| Memory of all processes of an idle `Isotape` | 15.6 → 15.7 MiB | +1.0, +0.8, +1.6 ±0.1 to 1.3 | 8.02 → 8.05 MiB | −0.8, +0.1, +1.9 ±1 to 2 |
| Memory of a waiting program | 1.37 → 1.37 MiB | −0.2, +0.1, +0.1 ±1 to 2 | 1.09 → 1.10 MiB | +0.6, +0.8, +0.4 ±1 |

¹ Series of 60 turns, since the starts differ much: six series of 12 turns had said +5 to +15 %, with a spread of 16 to
36. Given is the mean difference of the turns, each against the mean of its two before, in percent of the mean of all
before. Over all 180 turns it is +2.9 %, with a standard error of 1.2.

² With 100 modules in a run one took less time, and the change was a little larger: 7.65 → 8.22 µs, +8.6, +10.8 and
+6.9 % ±7 to 8. That is about 0.6 µs for each module.

³ After 5 runs, with `keepReady: 'nothing'`, so without an isolate made ahead.

⁴ All 30 were of one tenant, with the same heap limit, and in the placement by default a tenant has one process. What
each run counts of the heap of that process leaves room for 20 at a time, and the others start only when one of those
ends. The figures are of that, not of 30 programs that compute at once.

No difference was found in: an empty program, the same function again, a prepared environment, a program of 20 modules,
`JSON.parse` and `JSON.stringify` of a small and a large value, buffers of 4 KiB, shared bytes, large arrays, growing
arrays and Maps, `Intl`. For some of them the spread is above 10 % too, so a smaller difference can hide there: most of
all for shared bytes, with 10 to 45 on macOS and 24 to 38 on Linux.

**What these figures cannot show.** They are medians of programs that behave. What isotape does when a program takes too
much, and rare delays, are not in them.

## The counts of the hot path

The tests that count what a run costs ask for the same numbers as before: isolates, contexts, compilations, copies and
messages. One is new: a program that holds much memory at its end costs one message more, from the worker to the service
(#416). In the test one with a buffer of 12 MiB does not, and one with 17 MiB does.

## No valid overhead over bare V8

The harness itself was to say what `53a0601a` costs over bare V8. It refused three times on the same M2, though nobody
used it: 21 starts were disturbed each time, and 20 are allowed. Two full runs ended in `new-tenant`, which had 9 and 10
of these starts. A third one left that scenario out, with a switch added to the harness for it (`ca411b35`, not on
`main`), and ended in `first-run` of the second build. The limits stay as they are, so the
last valid full run is [the one of `73a85e5c`](2026-12-25-macos-arm64-73a85e5c.md), which had no `new-tenant` yet. Three
other scenarios gave [a valid result](2026-12-27-macos-arm64-71065586.md) later that day.

The harness allows others 0.25 processors. On this M2 they took about 0.33 while `new-tenant` ran and 0.37 in one look
at `first-run`; with runs of a small function it was 0.1, and 0.13 to 0.18 when nothing was measured. Of the 0.33 the
kernel had about 0.1, and `syspolicyd`, which checks programs that are started, 0.03. The samples of the processes do
not account for all of it: they leave out the smallest, and those that ended in between.

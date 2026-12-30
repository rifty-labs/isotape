# Host calls one after another, before and after a look before sleep

On Linux a program looks for up to 50 µs for its answer before it sleeps: "Before it sleeps" in
[docs/protocol.md](../../docs/protocol.md#before-it-sleeps). This is #525: `main` at `321c779a7` against `edd799778`. What came after that
asks the clock once more for each look, and was as fast beside it on another machine.

**A hint, not a valid measurement of the harness**: GitHub's shared runners, `ubuntu-24.04` with 4 processors, Node 24.14.1.
One service had a worker of each side, and they took turns: 40 rounds, or 150 where it says so. µs per call from Node, the
median; then the median change of the pairs, and in how many rounds the new one was faster.

| | EPYC 7763, two machines | EPYC 9V74, four machines |
|---|---|---|
| **2000 calls one after another** | 46.6 → 26.2, 45.5 → 27.2: -40, -39 % (37, 39) | 27.6 → 20.9, 27.5 → 22.4, 29.0 → 19.9, 28.5 → 19.7: -26, -21, -29, -30 % (38, 36, 36, 39) |
| the same with an `async` function | -44, -39 % (37, 38) | -28, -29, -25, -25 % (40, 39, 40, 37) |
| an object each way | -29, -31 % (34, 39) | -24, -22, -25, -24 % (34, 35, 38, 34) |
| the program keeps 80 MiB | -39, -44 % (37, 35) | -25, -24, -27, -24 % (37, 35, 38, 36) |
| 100 calls, with the start of the run, 150 rounds | 62.3 → 52.0, 63.6 → 49.2: -19, -20 % (134, 131) | -19, -15, -21, -20 % (149, 142, 147, 147) |
| 100 calls together | -1, +2 % (21, 20) | -4, -3, +13, -2 % (24, 25, 15, 21) |
| a function that takes 1 ms | -1, 0 % (26, 24) | 0, 0, 0, 0 % (26, 15, 19, 20) |
| 200 µs of computing after each call | -4, -4 % (29, 26) | -2, -1, -2, -2 % (33, 27, 27, 30) |
| answers of 20,000 bytes | +1, +6 % (18, 17) | -1, -6, +2, -2 % (22, 22, 18, 25) |
| two runs at once, one tenant | +2, -3 % (16, 25) | -3, +2, 0, +2 % (28, 20, 21, 17) |
| 12 tenants at once | 0, +1 % (19, 18) | +2, -2, +1, -1 % (16, 24, 18, 23) |
| a run without a call, 150 rounds | -4, +2 % (79, 71) | -6, +2, 0, -12 % (79, 70, 74, 83) |

With fewer processors for the service and all its workers (`taskset`):

| | EPYC 7763 | EPYC 9V74 |
|---|---|---|
| two processors, 2000 calls one after another | -13, -15 % (40, 40) | -16, -16, -20, -21 % (40, 40, 40, 39) |
| two processors, 4 tenants at once | 0, +3 % (20, 16) | -2, -1, -3, +2 % (27, 24, 23, 17) |
| two processors, 12 tenants at once | 0, -1 % (22, 28) | 0, +1, +2, +1 % (21, 13, 10, 18) |
| **one processor, 2000 calls one after another** | **+8, +5 % (2, 10)** | -4, +1, 0, +1 % (26, 18, 18, 19) |
| one processor, 4 tenants at once | 0, 0 % (21, 21) | -4, -3, -2, 0 % (26, 25, 24, 21) |
| one processor, 12 tenants at once | -1, +1 % (24, 16) | -1, 0, 0, 0 % (24, 27, 20, 19) |

- **`cpuMs` of a call**, of 2000 one after another: 19 to 21 µs became 25 to 26 on the 7763, 12 to 14 became 19 to 21 on the 9V74.
  With two processors 31 to 34 became 49 to 50, and 18 became 26 to 27. With an `async` function 22 and 23 became 25 and 32 on the
  7763, 12 to 14 became 19 to 20 on the 9V74. With one that takes 1 ms 47 to 48 became 47 to 50, and 33 to 35 became 35 to 36.
- **What was run**: `for (let i = 0; i < n; i++) sum += await host.next(i)`, where `next` gives back what it gets. The script is not in
  the repository.
- **`'shared-process'` and macOS** do not look, and are as before: within the spread on all twelve machines, six of them M1.
- **Why not on macOS**: in an earlier series on the same day four M1 runners looked too. 2000 calls one after another took 34, 25,
  17 and 12 % longer.
- **Why 50 µs**: in that series, on a Xeon Platinum and an EPYC 7763, 9V74 and 9V45, 20 µs gave -15, -9, -21 and -30 %, 50 µs gave
  -28, -39, -25 and -32 %, and 100 µs -29, -39, -30 and -31 %.

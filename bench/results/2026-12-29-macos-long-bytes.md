# Long bytes on macOS, with more room in the pipes, 2026-12-29

What #516 makes faster: a run with a long input, a long answer of a host function or a long result, in a worker process
that has large pipes. Three states of the code:

- **8 KiB**: `eca7ec4f`, `main` before the change. That is what macOS gives by itself.
- **64 KiB**: `afa46856`, the change with half the room. Not taken.
- **128 KiB**: `a89a905a`, the change. What came after it on its branch are docs and tests.

**This is not a valid result of the harness.** It was measured with a script of its own.

- **Apple M2, macOS arm64**, on power, 97 % idle before, Node 24.14.1. All sides built on it with the same toolchain.
- Three series. In each every case ran on all three sides right after each other, each in a Node process of its own, and
  the side that begins changes from series to series.
- The time is the one a caller waits, from `run` to its result, after six runs that do not count. Runs that count: 40 for
  1 MiB and for the host calls, 30 for 4 MiB, 15 for 32 MiB, 100 for the small program. One tenant, so all runs go to one worker process.
- The programs read one byte of every 4096, or fill the result.

Median in ms, and in brackets from a quarter to three quarters of the runs:

| Case | Series | 8 KiB | 64 KiB | 128 KiB |
| --- | ---: | --- | --- | --- |
| input of 1 MiB | 1 | 1.70 (1.40 to 1.81) | 0.97 (0.91 to 1.20) | 0.86 (0.82 to 0.95) |
| | 2 | 1.55 (1.38 to 1.67) | 0.70 (0.63 to 0.79) | 0.63 (0.55 to 0.75) |
| | 3 | 1.61 (1.41 to 1.80) | 0.69 (0.61 to 0.95) | 0.67 (0.57 to 0.78) |
| input of 4 MiB | 1 | 4.08 (4.02 to 4.25) | 1.62 (1.50 to 1.77) | 1.38 (1.26 to 1.54) |
| | 2 | 4.10 (3.90 to 4.20) | 1.75 (1.56 to 1.88) | 1.36 (1.29 to 1.57) |
| | 3 | 4.03 (3.91 to 4.12) | 1.67 (1.58 to 1.85) | 1.40 (1.24 to 1.48) |
| input of 32 MiB | 1 | 36.15 (35.51 to 36.57) | 9.19 (8.51 to 9.55) | 7.31 (6.68 to 7.74) |
| | 2 | 35.78 (35.38 to 36.09) | 10.34 (9.98 to 11.18) | 6.98 (6.66 to 7.42) |
| | 3 | 35.86 (35.04 to 35.98) | 10.67 (9.33 to 11.17) | 7.33 (6.66 to 7.53) |
| host answer of 32 MiB | 1 | 35.76 (34.42 to 36.09) | 11.04 (9.18 to 11.63) | 6.97 (6.45 to 7.31) |
| | 2 | 35.03 (34.11 to 35.19) | 9.16 (8.32 to 9.65) | 7.58 (6.86 to 8.34) |
| | 3 | 35.17 (34.45 to 35.48) | 9.28 (8.66 to 9.65) | 7.45 (6.84 to 7.79) |
| result of 32 MiB | 1 | 37.68 (36.92 to 38.94) | 13.67 (13.62 to 13.73) | 13.68 (12.67 to 13.83) |
| | 2 | 38.60 (37.47 to 39.10) | 13.42 (13.35 to 13.47) | 12.84 (12.62 to 12.99) |
| | 3 | 37.39 (36.51 to 38.05) | 14.77 (14.68 to 14.86) | 13.81 (13.62 to 14.02) |
| small program | 1 | 0.44 (0.31 to 0.51) | 0.44 (0.30 to 0.53) | 0.20 (0.15 to 0.35) |
| | 2 | 0.37 (0.27 to 0.50) | 0.36 (0.28 to 0.49) | 0.38 (0.27 to 0.54) |
| | 3 | 0.37 (0.29 to 0.49) | 0.36 (0.26 to 0.46) | 0.37 (0.28 to 0.45) |
| 100 host calls | 1 | 2.50 (2.21 to 2.61) | 2.37 (2.21 to 2.62) | 2.35 (2.18 to 2.55) |
| | 2 | 2.49 (2.22 to 2.76) | 2.37 (2.22 to 2.56) | 2.37 (2.20 to 2.55) |
| | 3 | 2.38 (2.22 to 2.58) | 2.36 (2.21 to 2.56) | 2.58 (2.37 to 2.96) |

- **128 KiB against 8:** an input of 1 MiB takes 49 to 59 % less time, one of 4 MiB 65 to 67 %, one of 32 MiB 80 %, a host
  answer of 32 MiB 78 to 81 %, and a result 63 to 67 %.
- **128 against 64:** for inputs of 4 and 32 MiB and for the host answer the median with 64 lies outside the range of 128
  in every series. The ranges themselves touch in some series, but not for the input of 32 MiB. For the input of 1 MiB and
  for the result the two are close.
- **Small things:** no change that all three series show. The 0.20 of the small program is one series, and the 2.58 of the
  host calls, too.

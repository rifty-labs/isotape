# Writing bigints in Node, 2026-12-26

One array of 40,000 IDs from `2n ** 60n` upwards, starting with a fresh writer. Both encoders produced the
same 400,004 bytes. These counts are for the service writing a value, whether as input or as a host answer.

| Work | `4f9bbbae` | Direct write |
| --- | ---: | ---: |
| Hex strings, temporary buffers and reversals, each | 40,000 | 0 |
| Copies from those buffers | 40,000 (320,000 bytes) | 0 |
| DataView objects | 0 | 4 |
| DataView word writes | 0 | 40,000 |
| Copies to grow the message | 3 (458,742 bytes) | 3 (458,742 bytes) |

Counted calls to `BigInt.toString(16)`, `Buffer.from` with hex, `reverse`, `set`, the DataView constructor,
`setBigUint64` and `Buffer.copy` separately from timing. A writer makes one view per buffer that receives a
one-word bigint. Zero needs only two bytes and no view. Wider values still go through hex. No change to
host calls or snapshot loads.

## Diagnostic only, all times [NOT VALID]

The machine was busy (one-minute load 48–52 on Linux x64, Ryzen 9 9950X, Node 24.16.0).
These figures cannot establish a speed-up. Each entry is the median of 21 differences in milliseconds
between writing the array and Node's V8 `serialize` on the same input, after ten warmups. The two take turns
going first. They use different wire formats. This measures encoding alone and excludes worker time.

| 61-bit IDs, start | `4f9bbbae` | Direct via Buffer | Direct via DataView |
| --- | ---: | ---: | ---: |
| 1 | 4.915 | 1.158 | 0.324 |
| 2 | 5.290 | 1.314 | 0.429 |
| 3 | 5.196 | 1.181 | 0.205 |
| 4 | 3.866 | 2.103 | 0.190 |
| 5 | 3.644 | 1.104 | 0.176 |
| 6 | 4.016 | 1.519 | 0.518 |

Each row ran in fresh processes from left to right on odd rows and right to left on even ones.
The middle column used `Buffer.writeBigUInt64LE` in place of the view. For the zero and 116-bit controls,
the ranges across the six starts were respectively 4.934 to 6.090 and 5.725 to 9.636 before,
−0.143 to −0.015 and 5.193 to 13.565 with the change. The wide case varied too much to draw a conclusion.

To compare the original and current writers with the same probe, from the repository root run

```sh
mkdir -p target/bigint-base/bench
git archive 4f9bbbae packages/isotape/src package.json | tar -x -C target/bigint-base
cp bench/bigint.ts target/bigint-base/bench/
for side in target/bigint-base . . target/bigint-base; do
  node "$side/bench/bigint.ts"
done
```

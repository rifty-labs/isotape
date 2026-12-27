# Three changes before and after, 2026-12-27

What #463, #459 and #464 make faster for a service that uses the Node package. Each head is compared with the commit it
was branched from, `4f9bbbae`.

**None of this is a valid result of the harness.** It was measured with scripts of its own, which do not check how quiet
the machine was.

- Six pairs: both sides right after each other, each in a Node process of its own, and the one that begins changes from
  pair to pair. A figure is the median of the six medians.
- The time is the one a caller waits, from `run` to its result, and in the first row from the first of many calls. The
  programs do nothing but take the input or write the lines.
- **macOS arm64:** Apple M2, on power, not used by anybody else, Node 24.18.0. Both sides built on it with the same
  toolchain.
- **Linux x64: a hint only.** A virtual machine of GitHub with 4 processors (AMD EPYC 9V74), Node 24.14.1.
- Do not compare the two platforms with each other: they are different machines.

| Change | Head | What is measured | macOS arm64 | in the six pairs | Linux x64, a hint | in the six pairs |
| --- | --- | --- | --- | --- | --- | --- |
| #463 | `59822d09` | 4096 runs of 128 tenants that are all at their limit are asked for, then one of a tenant that is not: from the first call to the result of that last one | 55.3 → 9.1 ms | −86, −84, −83, −85, −83, −83 % | 115.8 → 28.0 ms | −76, −76, −73, −77, −78, −70 % |
| #459 | `9a0486e2` | 40,000 BigInts of 61 bits as input | 9.10 → 4.02 ms | −56, −55, −57, −57, −55, −55 % | 12.6 → 6.9 ms | −42, −46, −45, −46, −46, −48 % |
| #464 | `44447efd` | 100 lines of the console, each an array with one text of 80 short stack traces | 7.65 → 3.55 ms | −54, −54, −53, −53, −54, −53 % | 13.1 → 6.8 ms | −46, −48, −47, −49, −49, −49 % |

Each is faster by more than 10 % in every pair on both.

The changes bring scripts of their own, which say what does not change:

- `bench/admission.ts` (#463) counts and measures no time: to queue the 4096 runs, the service looked at 516,160 waiting
  tenants before, and at none after.
- `bench/bigint.ts` (#459) measures only the writing of the message, less what V8's own serializer takes. On the M2 that
  was 5.1 to 5.3 ms before and 0.2 to 0.4 ms after, for the same BigInts. Those of 116 bits take as long as before.
- `bench/console.ts` (#464) has more kinds of text. On the M2 every text inside an array is faster, the least one full
  of control characters: about 54 ms before, 33 ms after. A text that is printed as it is takes as long as before.

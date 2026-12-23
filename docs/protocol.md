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
| 8–11 | total | length of the whole body, up to 4 GiB − 1 |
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
copies to grow. The worker has no such limit for `input`, so it grows with what arrives, to at most
twice that.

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
| 9 | `Uint8Array` | varint length, the bytes |
| 10 | array | varint count, the elements |
| 11 | object | varint count, then for each entry the key (a string without tag, at most 16,383 units) and the value |
| 12 | shared bytes | varint id. Only to the worker |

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
  them. The service needs Node 24.14.1 or newer. In 24.0.0 to 24.4.0 the seed does not protect ordinary
  names (CVE-2025-27209). In 24 before 24.14.1 and 25 before 25.8.2 it does not protect strings that look
  like array indexes (CVE-2026-21717). As keys the latter did not slow the reader in any version measured,
  22.22.1 to 26.15.1, since V8 keeps them as numbers. Elsewhere in the service they may.
- The size is what the value takes once it is there. While a bigint of more than 8 words is read, a copy
  of its words exists beside it, one bigint at a time.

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
- **Count in front**, not an end mark: V8 knows it before the first element.

## Copies

| | Writing | Reading |
|---|---|---|
| Service | value → message, once, and growth. Cutting copies nothing | none when a whole message arrives in one chunk, else one, into a buffer of the final size. Then message → objects, once |
| Worker | V8's heap → message, once, and growth. Cutting copies nothing | pipe → body, or straight to where shared bytes belong; growth, when the body has several frames. Then body → V8's heap, once |

On top of that:

- **Growth.** A buffer that is too small is replaced by one twice as large, and what is in it copied: less
  than twice the message's length in all. In the service it starts with 64 KiB; in the worker the core can
  give one that has room. In the service a small message is copied once more when it begins in a slab and
  does not fit into the rest of it.
- **The worker reads the pipe through a buffer of 16 KiB.** What it asks of the pipe in smaller pieces is
  copied once more out of it: a small message as a whole, and up to 16 KiB at each end of a full frame.
- **Bigints** go through a copy of their words: in the worker both ways, in the service when read, and as
  hexadecimal text when the service writes one.
- **Zeros.** The worker fills the place of a string or of bytes with zeros before V8 writes there. A known gap:
  the core may close it.

A small message costs the service no buffer of its own: messages are written into shared 64 KiB
slabs. A larger one gets its own, which the writer does not keep. In `isotape-protocol`, writing a value
into a buffer with room and reading one allocate nothing, except for bigints.

## The seam to V8

`isotape-protocol` does not know V8. The core gives it two traits. `Source` tells the shape of a
handle, fills byte slices inside the message, and hands out elements and properties. `Sink` makes
handles from slices of the message. The codec does the walking, depth, limits and the place in a
refusal. No tree is built in between. The tests implement both over a plain Rust enum.

## Testing

`cargo test` and `pnpm test` check the vectors, random values, and damaged bytes: a fixed number of
cases from a fixed seed. `tests/differential.rs` sends random and damaged values to Node over a real
pipe, cut at arbitrary points, and both languages must agree on the value and its size, or on the error's name.

A long run, for a change of the format or its readers: so many times the cases, from another seed.

```sh
ISOTAPE_TIMES=500 ISOTAPE_SEED=7 cargo test --release -p isotape-protocol
(cd packages/isotape && ISOTAPE_TIMES=100 ISOTAPE_SEED=7 pnpm test)

cargo install cargo-fuzz
cd crates/isotape-protocol
cargo fuzz run -s none value -- -runs=100000000 -max_len=4096
cargo fuzz run -s none frames -- -runs=100000000 -max_len=4096
```

`-s none` lets it build with the stable compiler. The crate has no `unsafe` code for a sanitizer to
look into.

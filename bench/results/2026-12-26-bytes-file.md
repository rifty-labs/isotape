# Finding room in a worker's file

Node 24.16.0 on Linux x64, with real files in `/dev/shm`. Each batch starts with no places in use.
V8 precise coverage counts how many times the allocator examines an occupied place while finding
room for the batch. The machine was busy, so these are work counts only. No times were measured.

| 64 KiB chunks | Scans at `4f9bbbae` | Scans with the cursor | Outcome on both |
| ---: | ---: | ---: | --- |
| 64 | 2,016 | 0 | file |
| 256 | 32,640 | 0 | file |
| 1,024 | 523,776 | 0 | file |
| 2,048 | 2,096,128 | 0 | file |
| 4,096 | 8,386,560 | 0 | file |
| 4,097 | 8,390,656 | 0 | no room, all places returned |

The cursor advances past a packed prefix within one batch. After skipping a gap, the search starts
over for the next chunk, which may be smaller. Fragmented batches can still require repeated scans.
The count excludes freeing places, including rollback. Each reservation still makes one place.
Appending uses `push`, which also avoids the empty array returned by `splice`. The number of byte copies,
worker round trips and snapshot loads is unchanged.

From the repository root, with at least 512 MiB free on the tmpfs, run the same probe against both trees.

```sh
before=$(mktemp -d)
git archive 4f9bbbae packages/isotape/src packages/isotape/package.json | tar -x -C "$before"
mkdir "$before/bench"
cp bench/bytes-file.ts "$before/bench/"
node "$before/bench/bytes-file.ts"
node bench/bytes-file.ts
```

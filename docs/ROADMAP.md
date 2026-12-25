# Roadmap

Agent-owned plan toward `GOAL.md`. Work items live as GitHub issues; this file holds the
stages and what closes each. Delete a stage's detail when it is done.

| Stage | What | Closed by |
|---|---|---|
| 0 Base | Cargo workspace, the prototype's worker split into modules, CI on linux-x64, `bench/` harness | The worker builds and its hostile-guest suite passes in CI |
| 1 API | The public API written first as README and examples (I5), then the Node client and the protocol under it | Examples run in CI against the real worker |
| 2 Core | Isolate life cycle, limits (heap, `ArrayBuffer`, CPU, wall time), termination, recovery | Hostile guests: OOM, endless loop, prototype poisoning, each with a known outcome |
| 3 Speed | Startup snapshot with a disk cache, spare isolates, code cache, shared bytes without a copy, native operations | Hot-path counts asserted in tests; overhead over bare V8 recorded |
| 4 Host functions | Async calls, binary codec, cancel, back-pressure | Fault tests: pipe closed, slow host, cancel mid-call |
| 5 Placement | Shared process and process per trust domain, chosen by the consumer (I3); OS sandbox of the worker; protocol fuzzing | The worker cannot open a file or a socket; a crashed domain takes no other with it |
| 6 Comparisons | `bench/compare`: isolated-vm, GraalVM, QuickJS, secure-exec and what else is real (I6) | One command reproduces the published table |
| 7 Packaging | Platform packages, release pipeline, V8 bump routine | `npm install` on a clean machine, no compiler |
| 8 rifty | `@riftydev/isolate-host` on isotape | Its existing tests pass |

Stages 1 to 6 overlap; 0 comes first, 8 needs 2 to 5.

## Known facts (checked 2026-12-23)

- The prototype is in `prototype/`: one 2154-line `main.rs`, measurements in `REPORT.md`. Its
  figures were not re-run since. Built snapshots, binaries and rifty's `guest.js` bundles
  were left out; `REPORT.md` §5 says how each was made.
- `v8` crate 158.1.0 (2026-12-08). By the crate's versioning rule that is V8 15.8, not the
  14.x the report names. The V8 in it is our own build of the same line since 2026-12-25: `docs/v8-bump.md`.
- Prebuilt V8 with pointer compression exists for linux-x64 (glibc) and macOS only. Not for
  linux-arm64, musl or Windows; those have prebuilt V8 without it.
- No prebuilt V8 with the V8 Sandbox; it needs a source build. Per the report it also rules
  out the zero-copy shared buffer. With it, V8 takes for a buffer only memory inside that sandbox, and
  ours lies outside. So long bytes could not stay in the message they came in either ("Copies" in `docs/protocol.md`).
- First platforms: linux-x64 and macOS-arm64. linux-arm64 and Alpine later, without pointer
  compression (manager's default, the user may overturn).
- Reference under Apache-2.0: `rivet-dev/agentos` went the same road (V8 in a Rust sidecar,
  snapshot cache on disk, separate `ArrayBuffer` budget, CPU-time limit).

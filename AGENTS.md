# AGENTS.md — binding rules, all coding agents

`CLAUDE.md` is a symlink here; edit here. Keep this file under 60 lines: a new rule enters
only after the second incident of one class, and names it.

# Mission

`isotape`: a very fast bridge over V8 isolates, safe for hostile code. Destination and
invariants: `GOAL.md` (user-owned, never narrowed). Stages: `docs/ROADMAP.md`. Decisions that
cannot be undone: `docs/decisions.md`, one paragraph each.

Two priorities, equal: speed and safety. Anchor every trade-off to them and to the scenarios
in `GOAL.md`. A conflict between the two is the user's to decide.

## Speed

- The measure is overhead over bare V8 in the same run, never absolute milliseconds.
- The hot path is counted: copies, host round trips, snapshot deserializations, allocations.
  A change that raises a count says so in the PR and why.
- No clock, sleep or RSS amount in a blocking test. Time is measured by `bench/` on a quiet
  machine, one engine after another on the same machine, and the figures are committed.
- A PR that claims a speed-up carries before and after from the same machine.

## Safety

- Guest code is hostile; so is every byte that crosses the protocol.
- `unsafe` is normal here: V8, `mmap` and the allocator need it. Each block carries a
  `// SAFETY:` comment naming the invariant it relies on; reviewers attack those first.
- A limit is tested with a hostile guest and a known outcome: which termination, what the
  next call sees.
- A gap is a loud error with a name, never a silent fallback or a value made up.

## API and words

- A public API lands with its documentation and a runnable example in the same PR; examples
  run in CI.
- Errors and docs in plain words: what happened, what to do. No jargon the reader has not
  been given.

## Tests
- [Focused Rust tests and repeated sleep-and-tail waits](docs/protocol.md#running-one-rust-test).
- Found a bug: a failing test first, then the fix. Never edit a test to make code pass.
- No mock of what we build. Real V8, real processes, real pipes.
- A red stays red: no re-run into green. A red the diff does not explain gets an issue.

## Confirm first

Publishing (npm, crates.io, making the repository public), spending outside CI and boat,
deleting user data. Everything else: decide and continue.

## Done (per PR)

- [ ] serves `GOAL.md`; nothing the contract is deliverable without
- [ ] `cargo fmt --check`, `cargo clippy -- -D warnings`, tests, typecheck: green in CI
- [ ] hostile-guest and fault tests for what it touches (limits, protocol, concurrency)
- [ ] hot-path counts stated when the PR touches the hot path
- [ ] docs and example for every public API it adds or changes
- [ ] draft PR, then an outside review (`isotape-review`), merged on a head the review left
      clean

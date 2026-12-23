# isotape

A very fast bridge over V8 isolates, for running untrusted JavaScript from a service.

Not usable yet. What it is for: [`GOAL.md`](GOAL.md). Where it stands:
[`docs/ROADMAP.md`](docs/ROADMAP.md). Rules for agents: [`AGENTS.md`](AGENTS.md).

`prototype/` holds the experiment this grew from (a standalone Rust worker over the `v8`
crate, measured against `isolated-vm` and GraalVM) and its report. It is reference material,
not the product.

MIT.

## Build and test

Needs linux-x64 with glibc, [rustup](https://rustup.rs), Node 24 and pnpm. The first build
downloads a prebuilt V8 (about 40 MB); no C++ compiler builds it.

```sh
cargo test                    # the Rust crates, against real V8
cargo run -- --version        # the worker, and the V8 inside it
pnpm install
pnpm typecheck && pnpm test   # the npm package
```

CI also runs the two checks below. The second one also fails on an `unsafe` block without a
`// SAFETY:` comment.

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings -D clippy::undocumented_unsafe_blocks
```

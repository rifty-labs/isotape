# isotape

A very fast bridge over V8 isolates, for running untrusted JavaScript from a service.

Not usable yet. What it is for: [`GOAL.md`](GOAL.md). Where it stands:
[`docs/ROADMAP.md`](docs/ROADMAP.md). Rules for agents: [`AGENTS.md`](AGENTS.md).

`prototype/` holds the experiment this grew from (a standalone Rust worker over the `v8`
crate, measured against `isolated-vm` and GraalVM) and its report. It is reference material,
not the product.

MIT.

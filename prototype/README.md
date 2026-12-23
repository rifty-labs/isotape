# Prototype (2026-12-11..13)

The experiment from the rifty repository (`experiments/v8-direct`), copied as it was. Reference
only: read it, measure against it, do not build on its file layout.

- `REPORT.md`: what was measured and how. Figures not re-run since.
- `rust-worker/`: the standalone worker (one `main.rs`).
- `cpp-addon/`: the Node addon variant, kept for comparison.
- `bench/`: suites against rifty's `guest.js`; `purejs/`: plain-JS comparison with
  `isolated-vm` and GraalVM.
- `*.html`: explainers written for the user.

Left out: built snapshots, binaries and rifty's `guest.js` bundles (`REPORT.md` §5).

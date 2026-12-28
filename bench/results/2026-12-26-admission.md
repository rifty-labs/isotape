# Queueing runs at the tenant limit

```sh
cargo build --release -p isotape-worker
node bench/admission.ts target/release/isotape-worker
```

Each of 128 tenants has its one allowed run waiting on a host call. One more run could start for another
tenant. The probe queues 4,096 runs in turn for those 128 tenants, counts work during those calls to
`run`, then releases the host calls and checks every result.

| Same machine and release worker, Node 24.16.0 | Scans of the tenant line | Tenants visited | `Line.set` calls | `Line.delete` calls |
| --- | ---: | ---: | ---: | ---: |
| Before (`4f9bbbae`) | 4,096 | 516,160 | 516,288 | 516,160 |
| Skip scans when the new run must wait | 0 | 0 | 4,224 | 128 |

These are counts on a busy machine. The heap calls include the temporary heap used to visit tenants in
order. What remains is one insertion per run, one per tenant, and one check per tenant to remove it from
the line of runs sent back by workers. Those removals find nothing here.

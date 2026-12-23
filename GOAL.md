# Goal

User-owned. Agents never narrow, drop or reinterpret it. A premise proves false, or the goal
can't be met without changing it: ask the user, with the probe or failing test attached, and
go on with whatever the question doesn't block.

## Outcome

`isotape`: a very fast bridge over V8 isolates. A service gives it untrusted JavaScript and
gets the result back, with hard limits, at a cost close to bare V8.

User, 2026-12-23: «очень быстрый мост над v8». «Приоритетов два. Скорость и безопасность.
Эта штука должна быть очень быстрой и точно так же, как в Рифте, мы боремся за совместимость
[...] точно так же здесь мы должны бороться за скорость.»

## Scenarios

1. **rifty isolate host.** `@riftydev/isolate-host` runs on isotape in place of
   `isolated-vm`, its consumers change nothing, its existing tests pass.
2. **A service runs its customers' functions.** Many small programs from many tenants, hot
   path in single milliseconds or less, host functions the service passes in.
3. **One agent, many turns.** The same tenant runs program after program; a fresh isolate
   each time costs almost nothing.

## Invariants

- **I1 Speed.** Every operation is judged by its overhead over bare V8 doing the same thing
  in the same run. A known overhead that is not the physical floor is a recorded gap, never
  a silent one.
- **I2 Safety.** Guest code is hostile. No guest input crashes the host, reads another
  guest's data, or passes its limits (heap, `ArrayBuffer` memory, CPU time, wall time) by
  more than the documented bound. A V8 bug must not hand one tenant another tenant's memory
  in the default placement.
- **I3 Placement is the consumer's choice.** User: «хочется чтобы можно было выбирать
  снаружи как хостить». The consumer picks, from outside, where isolates live: one shared
  process (fastest, densest, the isolate is the only boundary), or a process per trust
  domain inside an OS sandbox (default). A V8 Sandbox build may join later. Nothing in the
  core assumes one placement.
- **I4 No speed tests in the gate.** User: «тестов на скорость мы не гоняем, потому что я не
  верю, это все будет суперфлаки». Blocking checks assert counts (copies, round trips,
  deserializations), never time or RSS. Time is measured apart, on a quiet machine, and
  recorded.
- **I5 Clear API, clear words, examples from the start.** User: «Хочется понятный api еще
  иметь и понятные тексты и примеры сразу». A public API lands with its documentation and a
  runnable example in the same PR. Errors say what happened and what to do.
- **I6 Comparisons.** User: «по основным метрикам сравнения с isolate-vm graalvm и другими
  альтернативами. Во все тесты пихать не надо». A published table on the main metrics
  against `isolated-vm`, GraalVM and the other real alternatives, reproducible by one
  command, outside the test suite.
- **I7 Fresh V8.** isotape follows the newest `v8` crate: security patches first. It does
  not pin Node's V8.
- **I8 Nothing of rifty in the core.** The core knows isolates, snapshots, shared bytes,
  native operations, host calls and limits. It does not know Node, `node_modules` or rifty's
  formats.

## Not goals

- A drop-in `isolated-vm`: no synchronous calls into host JavaScript, no live references
  between isolates.
- A Node-compatible environment inside the isolate. That is rifty's.
- An own JavaScript engine or an own V8 fork.

## Decided by the user

- 2026-12-23: fresh V8; repository in `rifty-labs`; placement chosen by the consumer, process
  per trust domain by default; manager and authors Claude Opus 5.6, reviewers Claude Opus
  5.6 and Astra 6.3; no budget cap, fastest development; development on homeserver.

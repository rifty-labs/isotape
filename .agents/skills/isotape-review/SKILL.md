---
name: isotape-review
description: Outside review of a PR by a Claude and an Astra reviewer; this thread verifies, fixes and repeats until both are satisfied. Use when the manager or the author starts a review of a PR.
---

# isotape-review

Two reviewers from different providers review the PR; you verify each finding, fix, and send
the work back until both are satisfied. You own the branch from the first round. The report
goes to the manager and the user, never into a PR description, comment or commit message.

## Reviewers

| Reviewer | Model | Options |
| --- | --- | --- |
| Claude Opus 5.6 | `claude-opus-5-6` | `effort: high`, `ultracode: false` |
| Astra 6.3 | `gpt-6.3-astra` | `reasoningEffort: high` |

Reviewers the user names replace these. `orchestrator_capabilities` resolves the provider
instances and `delegate_task` starts both in parallel. A reviewer you cannot reach is
reported, never substituted.

Both get the same brief: the head SHA, the claim (PR body, else commits), `GOAL.md`,
`AGENTS.md`, the surfaces below and the severity scale. Never the author's conclusions. They
stay read-only and return findings only to you.

## Surfaces to attack

1. **Safety.** Every `unsafe` block against its `// SAFETY:` comment; lifetimes of V8
   handles and isolates; which thread touches what; every byte read from the protocol or the
   guest; what a hostile guest does to each limit.
2. **Speed.** The hot path the PR touches: copies, host round trips, deserializations,
   allocations, locks. A speed claim without before and after from one quiet machine is not
   a claim.
3. **Correctness and regressions.** Whether a test pins each defect.
4. **API and words.** Would a reader who has only the README use it right? Does the example
   run? Do the errors say what to do?
5. **Cost of the approach.** Machinery the claim is deliverable without.

## Findings

A reviewer's label is a claim. You grade on the evidence, never to end the loop.

- **blocker**: the intended case is wrong, or a guest can break a limit or the host. Fix.
- **should**: a real defect the PR's users will hit. Fix.
- **nit**: everything else, whatever the label. A next step in the report, not a change.

Recurrence across rounds decides how big the fix is:

- A class seen for the first time: the smallest fix. Delete or narrow before adding a flag,
  guard, lock or helper.
- A class an earlier round fixed comes back: the design is likely wrong one level up. Weigh a
  change that removes the class (a contract, a seam, a structure) and tell the manager.

Before the next round, cut what review added and no longer needs.

## Rounds

A round is one full pass by both reviewers; a fresh review after fixes starts a new round.
Each reviewer scores the work out of 10. Edits wait until no reviewer reads the checkout.

After every round send the manager a few lines and go on: confirmed findings, how many were
in your own fixes, a class that came back, CI, rounds you expect.

Done when the latest round of each reviewer raises no blocker or should you confirm, and CI
is green on that head. Report the clean head SHA, the scores per round, and the nits left.

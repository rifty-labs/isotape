---
name: isotape-review
description: Outside review of a PR by reviewers from different providers; this thread verifies, fixes and repeats until they are satisfied. Use when the manager or the author starts a review of a PR.
---

# isotape-review

Reviewers from different providers review the PR; you verify each finding, fix, and send
the work back until they are satisfied. You own the branch from the first round. The report
goes to the manager and the user, never into a PR description, comment or commit message.

## Reviewers

| Reviewer | Model | Options | Takes | When |
| --- | --- | --- | --- | --- |
| Claude Opus 5.6 | `claude-opus-5-6` | `effort: high`, `ultracode: false` | every surface | each round |
| Astra 6.3 | `gpt-6.3-astra` | `reasoningEffort: high` | every surface but **Safety** | each round |
| Neon (Gemini 4) | `gemini-4-neon` | `thought_level: xhigh` | **Safety** | once, see [Neon](#neon) |

Reviewers the user names replace these, and each takes every surface in each round unless the
user says otherwise. `orchestrator_capabilities` resolves the provider instances and
`delegate_task` starts the reviewers of a round in parallel. A reviewer you cannot reach is
reported, never substituted.

Each brief has the head SHA, the claim (PR body, else commits), `GOAL.md`, `AGENTS.md`, the
reviewer's surfaces from below and the severity scale. Never the author's conclusions. They
stay read-only and return findings only to you.

A reviewer sees nothing but its brief. So the rules for builds, tests and hostile input from
your own brief go into each one, word for word. If you have none, ask the manager.

Astra's brief also says that **Safety** is another reviewer's and stays out of its job.

A job on **Safety** is named for what it is: check this part of our own project for
vulnerabilities, so that we can mend them. It names the files, the promise of `docs/api.md` to
check, and what comes back: the place, how it shows, the smallest fix. Write "check", not the
language of attack. It stays true: a job that needs hostile programs written and run says so.

A provider's safeguard stops a job: cancel it. The stopped part goes to the provider meant for
it (Neon), or to the manager as unread, never again in other words. The rest may go to the same
provider once more, with the stopped part named as left out.

### Neon

Astra's provider declines hostile programs, limits, a taken-over worker, `unsafe` and
lifetimes, so Neon is the second reviewer for **Safety**. A PR that touches nothing of it goes
without.

- **When.** Once per PR, beside the Opus of the round you expect to be the last. A fix for
  its finding starts a new round, and Neon reads again only if the fix changed the code it
  read. A PR whose rounds are over still gets it before the merge.
- **Where.** `role: review`, `isolation: worktree`.
- **The brief** is one task, and says besides the above: that this review of our own code is
  authorised; what the PR defends and what must not be possible; what is known and accepted,
  and what was tried in vain, as facts and without a verdict.
- **Its findings** are often plausible and wrong. Play each one yourself before it counts.

## Surfaces to check

1. **Safety.** Every `unsafe` block against its `// SAFETY:` comment; lifetimes of V8
   handles and isolates; which thread touches what; every byte read from the protocol or the
   guest; what a hostile guest does to each limit, and a worker it has taken over to the
   service. In `'shared-process'`: can one tenant make others wait, pay or lose their run?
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

A hole (`SECURITY.md` says what counts) that is already on `main`, or a fault of V8 that is not
published, goes to the manager alone, before any commit, test or issue: the repository is
public, its branches too. A hole that only this PR's own code opens is a blocker like any other.

Recurrence across rounds decides how big the fix is:

- A class seen for the first time: the smallest fix. Delete or narrow before adding a flag,
  guard, lock or helper.
- **Stop and look at the design** before the next fix when one of these holds: a class an
  earlier round fixed comes back; a blocker sits in a fix from an earlier round; an honest
  program is worse off than on `main`; three rounds each raised a new confirmed blocker. Send
  the manager one page: what `main` promises today; what the simplest limit, or an honest
  sentence in the docs, would cost; what the rule has to guess. Fix nothing until the manager
  answers: another design, or "the design is right, go on".

Before the next round, cut what review added and no longer needs.

## Rounds

A round is one full pass by the reviewers whose "When" is each round; a fresh review after
fixes starts a new round. They score the work out of 10; Neon gives no score. Edits wait until
no reviewer reads the checkout.

After every round send the manager a few lines and go on, unless a design decision is pending: confirmed findings, how many were
in your own fixes, a class that came back, CI, rounds you expect.

Done when a round on the final head raises no blocker or should you confirm, Neon has read
what it takes, and CI is green on that head. If a part stays unread because a reviewer was
stopped or out of reach, say which: the manager decides on the merge. Report the clean head
SHA, the scores per round, and the nits left.

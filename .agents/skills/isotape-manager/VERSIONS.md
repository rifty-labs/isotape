# isotape-manager versions

For comparing runs. A version is a way of working; wording fixes keep the number.

`SKILL.md` holds how the manager manages. Repo mechanics go to `AGENTS.md` or `docs/`, never
here: in rifty, six CI PRs of December 2026 wrote theirs into the skill and doubled it.

| Version | From | How the manager works | Known result |
|---|---|---|---|
| 1 | 2026-12-23 | rifty-manager version 3, carried over: sees every round as a short summary, relays nothing, looks when a PR leaves its forecast or stops halving. No merge queue: squash-merge on green CI. | |
| 2 | 2026-12-28 | Four signals stop a review until the manager has decided on the design. Version 1 had two of them as advice, and #443 went through eight rounds before the user asked why. | |

What rifty learned before this version: a manager that relays every finding woke 571 times in
three days (~$322, longest review 11 rounds); a manager that hears only the start and the cap
missed a review of 21 rounds. Baseline carried over: confirmed findings halve each round.

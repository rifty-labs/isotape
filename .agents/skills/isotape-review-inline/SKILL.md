---
name: isotape-review-inline
description: User-driven inline review of a PR or branch along eight axes. No verdict file, no merge authority. Invoke only on explicit user request.
argument-hint: "[PR number | base ref]  (default: origin/main)"
disable-model-invocation: true
---

Review here, in this context. No subagent, no delegate, no verdict file.

## Input

- PR number: `gh pr view <n> --json body,headRefName,baseRefName`; diff the branch against
  `origin/<baseRefName>`.
- base ref: current branch against it.
- empty: `origin/main`.

Uncommitted changes are part of the review. Read the full diff and every changed test. Judge
evidence, never the implementer's summary.

## The claim

Completeness, Goal drift and Scope compare the diff to what the work says it delivers. Take
the first that exists: what the user names on invocation; the PR body; commit messages.
Nothing usable: say so, judge the other axes, and ask the user what the change was for.

## Axes, once, in order

1. **Completeness**: everything the claim promises is delivered; nothing deferred.
2. **Goal**: serves `GOAL.md` and its invariants; nothing of rifty in the core.
3. **Goal drift**: delivery matches the claim; scope changes explicit, not silent.
4. **Approach cost**: machinery the claim is deliverable without is a blocker; plain
   shrinkage is a note.
5. **Scope**: every changed file justified by the claim.
6. **Safety**: `unsafe` against its `// SAFETY:` comment, handle and isolate lifetimes,
   threads, protocol and guest input, limits under a hostile guest.
7. **Speed**: hot-path counts (copies, round trips, deserializations, allocations); speed
   claims carry before and after from one quiet machine.
8. **API and words**: docs and a runnable example for each public API; errors say what
   happened and what to do.

Bugs and regressions belong to the axis they break; say whether a test pins each. Every
finding cites `file:line` from the diff; no citation, no finding. Blocker: breaks the claim,
correctness or a limit. Concern: everything else.

## Take

After the axes: what you think of the change as a whole. First person, opinions allowed.
Direction; what feels off or surprisingly good; what you would have done differently; what
worries you that no axis caught. Do not repeat axis findings. Five to fifteen lines.

## Output

- verdict (`pass` / `concern` / `blocker`) and a one-line merge call;
- **What**: 3 to 7 numbered lines one level above the diff: the outcomes the change delivers
  for a consumer; no files, no mechanisms;
- big diff: a 5 to 10 line map of the change by area, each tied to its outcome;
- the eight axes in order, each: verdict and findings;
- **Open**: what the claim still leaves uncovered;
- **Take**.

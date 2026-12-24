---
name: finalize-pr
description: Take the current work to a finished, review-ready PR. It does everything /ship-pr does EXCEPT the merge. Makes sure a ticket and a correctly named branch exist, self-reviews, opens a DRAFT PR, loops the Kory Source gate on the draft, marks it ready, then fixes required CI and earns the gate again on the final head. Use when the user says "finalize pr", "finalize-pr", "get this review-ready" or "finish this PR (don't merge)". STOPS at a green, reviewed, ready PR. The human owns the merge (that is /ship-pr).
---

# finalize-pr

First read [Repository and skill paths](../ship-pr/references/repository.md). It says
which copy of the scripts to run and which repository rules apply. `main` below stands
for the default branch.

## Hard rule: never merge, never deploy

- Never run `gh pr merge`, with any flag, or the REST merge endpoint.
- Never start a deployment.
- Do not mark the ticket done. That happens at the merge.
- "Finished" means all three: the PR is marked ready, required CI is green on the head,
  and the [Kory gate](../ship-pr/references/kory-source-gate.md) holds on the head. An
  absent gate review is not finished. Report that state and stop.
- The outage waiver belongs to an authorized `/ship-pr`. Run the waiter without `--ship`.
  If the gate is missing during an outage, report it as pending.
- When the diff holds SQL, runbook commands or snippets, name in the handback what has to
  run again at the merge ([traps](references/review-loop-traps.md)).

"Now merge it" in a later turn is `/ship-pr`. Do not merge from this skill.

## 0. Ticket

Use the ticket the user named, or the one in the branch name or commits. Create one only
when the repository's workflow needs a ticket and none exists. Follow the repository's
tracker rules, or the [Linear skill](../linear/SKILL.md). Take the title and description
from the actual diff. Ask for the project when it is unclear.

## 1. Branch

Name the branch the way this repository asks. Stay on a branch that is already right.

- On `main`: `git fetch origin`, then `git checkout -b <branch> origin/main`. Changes that
  are not committed come along.
- On a wrongly named branch: cut the new branch from `origin/main` the same way, then
  `git cherry-pick` the commits left on the old one.
- In a worktree you may not be able to check out `main`. The command above does not need
  it. Do not touch a checkout that another session uses.

## 2. Author self-review before the push

Follow [the author pass](../review-pr/references/author-pass.md) on the commit you will
push. Fix Blockers, commit, then record the pass before `git push`. Each later push needs
a new record, a new comment and a description update. Run the checks this repository's
instructions require.

## 3. Push and open a draft

Push without a rebase: `git push --force-with-lease -u origin <branch>`. Rebase only as
[this rule](../ship-pr/references/rebase-only-when-needed.md) says.

```bash
gh pr create --draft --base main --head <branch> --title "<title>" --body-file <body.md>
```

The body holds the author section and what the PR template or `CONTRIBUTING.md` asks. Use
`--body-file`, because `\n` inside a quoted `--body` stays a backslash and an n.

Show the full PR URL as soon as it exists, and in every status update after that.

## 4. Loop on the draft until the Kory gate holds

Each round:

1. **Read the gate of this head**, with the review body and all inline findings. "No
   inline findings" is not "no findings". CI green is not review clean.
2. **Sort the findings.** A Blocker blocks. A Warning gets one fix cycle. Fix nits and
   clear bugs. Take design feedback to the user. A decision row or a `HUMAN ATTENTION:`
   finding never blocks: apply the owner's recorded rules, fix what you can, and list the
   rest in the report. A failed required check is a finding of the same round.
3. **When a finding and the code disagree, read the code** on the pushed branch, and the
   path the caller really reaches:

   ```bash
   git show origin/<branch>:<path> | grep -n "<the guard the finding says is missing>"
   ```

4. **Push the batch once**, after step 2 records the commit. Never push to get a review.
5. **Post one PR-level summary** that starts with `🤖`. Do not reply inline. A kept
   deviation names the finding, the code and the reason. Then request the re-review with
   Kory Source's `request_review` MCP tool or a separate PR comment that says only
   `@kory-source re-review`. Do not ask for another reviewer.
6. **Wait with `<ship-pr>/scripts/wait-for-pr-feedback.sh <n>`** in the background. How to
   start it and what each verdict means: [Waiting on a PR](../ship-pr/references/ci-wait.md).
   `waiting-for-kory` means request the review, keep waiting and say so.

## 5. Mark ready, then CI and the bar again

1. `gh pr ready <n>` when the draft is clean. It can start another CI run on the same sha.
   Check that the run registered before you trust a green read.
2. Wait again. On a required CI failure or a finding, fix and push. The PR stays ready.
3. After every push the new head needs its own gate review. Request it.

Order and edge cases: [Draft-first loop](references/draft-first-loop.md).

## 6. Report and stop

When the PR is ready, required CI is green and the gate holds on the head:

- Read the gate once more. Answer the opinion findings as "Opinion findings at merge" in
  the gate reference says. That needs no push.
- Never push again just to catch up with `main`.
- Report the full PR URL, the CI state, the Kory state with any open Warnings, and "ready
  for your review. I did not merge. `/ship-pr` merges it."

## Stop and ask

- A finding asks for a design or behavior change, or conflicts with the ticket.
- The same Blocker or Warning comes back for a third round.
- The gate review is absent 30 minutes after the head commit. Request it, say
  so and keep waiting.

## Do not

- Push before the author pass is recorded for that sha.
- Mark ready before the draft is clean, or finish on a review of an older head.
- Call a finding stale unless an earlier round read it.
- Finalize someone else's PR without being asked.

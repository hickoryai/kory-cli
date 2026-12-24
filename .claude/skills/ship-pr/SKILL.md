---
name: ship-pr
description: Ship an authorized GitHub pull request in the current repository. Push the branch, open or update the PR, verify required checks and exact-head review, then merge using the repository's permitted method. Use for "ship it", "ship pr", "merge it" or "get this to prod".
---

# ship-pr

First read [Repository and skill paths](references/repository.md). It says which
copy of the scripts to run and which repository rules apply.

"Ship" means **merged into the default branch**. The review bar is the
[Kory Source gate](references/kory-source-gate.md). `main` below stands for the
repository's default branch.

## Preconditions

- The user asked for this ship, or a live grant covers this PR and head.
- The work is committed on a branch named the way this repository asks.
- The checks this repository's instructions require have passed. Do not ship
  unverified work.

## Sequence

0. **Author self-review before the push.** Follow
   [the author pass](../review-pr/references/author-pass.md). Record a pass for
   this commit, then push. Each later push needs a new record, a new comment and
   a description update.
1. **Push. Rebase only when needed.** Use `git push --force-with-lease`. Rebase
   only for a conflict, a required CI failure that a fix on `main` resolves, or a
   rule of this repository. Never rebase to catch up or to retry a flake. Rebase
   and push as separate commands. Reasons and recipes:
   [Rebase only when needed](references/rebase-only-when-needed.md).
2. **Open the PR as a draft.** If none exists, run
   `gh pr create --draft --body-file <body.md>`. The body holds the author
   section and what the repository's PR template asks. Kory Source reviews drafts.
3. **Loop on the draft until the Kory gate is clean**, or the ship waiter prints
   `outage-draft`. Then run `gh pr ready <n>` and earn the bar again on the head
   after ready. Order: [Draft-first loop](../finalize-pr/references/draft-first-loop.md).
   - A Blocker blocks. A Warning gets one fix cycle. A `HUMAN ATTENTION:` finding
     and a decision row never block and need no push. List them for the user.
   - A failed required check is a finding. Fix it with the review findings.
     Optional checks are informational. Never wait for them, rerun them or start
     a fix cycle for them.
   - **Batch every fix into one push.** Collect the Blockers, the Warnings and
     every failed required check. Fix, test, record the pass, then push once.
   - Post one PR-level summary per batch that starts with `🤖`. Do not reply inline.
     A kept deviation names the finding, the code and the reason there.
   - Then request the re-review with Kory Source's `request_review` MCP tool or a
     separate PR comment that says only `@kory-source re-review`. Never push to get
     a review.
   - Fix nits and clear bugs. Take design feedback to the user.
4. **Merge on green required CI and the review bar**, both on this exact head.
   Read the gate reference again on the final head.
   - Start `scripts/wait-for-pr-feedback.sh --ship <n>` and act on its verdict
     (see "Drive the endgame"). Merge only after `complete` with `bar=kory` or
     `bar=outage-waiver` and zero Blockers.
   - Use the verdict's full `head=` sha for the final review read and the merge.
     For an outage waiver, add `--outage --report` to that read, so any Blocker on
     the head still blocks.
   - Answer the opinion findings. This never blocks. See "Opinion findings at
     merge" in the gate reference.
   - Run the preflight. It prints the permitted merge method:

     ```bash
     <ship-pr>/scripts/ship-target.sh <n> <full-sha>
     gh pr merge <n> --repo <owner/repo> <printed-method> --match-head-commit <full-sha>
     ```

     `<printed-method>` is the flag the preflight printed. If the head moved, wait for the new
     head's verdict. **Do not use `gh pr merge --auto`**: it fires on green CI and
     merges past open findings. Never use an admin override. Follow a required
     merge queue.
   - A merge from a worktree can print a local cleanup error after the remote
     merge worked. Check `gh pr view <n> --json state` before you try again.
5. **On a required CI failure**, show the failing check and its log lines as they
   are, fix it on the branch, and go back to step 1. The PR stays ready. Never
   merge over a failed required check.
   - A known flake gets `gh run rerun <run-id> --failed`, not a push. It keeps the
     sha, so the review stays valid. Rerun at most twice. A third failure is real
     until proven otherwise.
   - `cancelled`, `queued` or an hours-long `in_progress` is not a code failure.
     Read [CI that is not a code failure](references/ci-outage.md) first.
6. **The ship is done at MERGED.** Do not wait for a deployment unless the user or
   the repository asks for it. To confirm one, ask whether this commit is in what
   is serving, not whether a deploy ran: a deploy that starts after your merge can
   still have been cut before it.
7. **Close the loop.** Follow the repository's after-merge steps, if it names any.
   Mark the ticket done when the tracker did not do it by itself. Take the ticket
   id from the PR, not from the deleted local branch.
8. **Stacked PRs.** Merge the base-most PR first. GitHub retargets the rest. Go
   back to step 1 when the next PR was also asked for.

### Checked-in commands and queries

SQL, runbook commands and documentation snippets can be right at review and broken
at merge, because a schema or tool changed in between. When the diff holds any,
check them again before the merge.

- Run only what is read-only. A block that writes, deletes, deploys or starts a
  job is not a check. Verify it by reading, or in a local throwaway copy. If that
  does not settle it, say so in the PR and let the human decide.
- Take the text from the rendered page, not your editor. Make errors stop the
  command. Read the output: an empty result still exits 0.

### Never push to a green, reviewed PR to make it current

When CI is green and the review is clean on this head, merge it even if `main`
moved. A catch-up push resets both for no gain. The exception is a repository that
requires branches to be up to date.

## Drive the endgame

Once the PR is ready, steps 3 to 5 are yours through the merge. Stopping without
the waiter has not shipped anything.

**The wait is `<ship-pr>/scripts/wait-for-pr-feedback.sh --ship <n>`, run in the
background from the repository checkout.** It exits with one verdict when there is
something to read.

- **Kory Code or the kory CLI:** use the router's `background_start` with the
  script as `command` and `["--ship", "<n>"]` as `args`. Leave `wake_on_exit` on
  and end the turn.
- **Claude Code on a laptop:** run the script path itself with the Bash tool's
  `run_in_background`. Claude Code resumes you when it exits. No setup is needed on
  macOS. The waiter takes its helpers from the merge base.
- **Another CLI:** use its background tool when that resumes you. Otherwise run it
  in the foreground with a budget below the tool's time limit, and start it again
  while it prints `none`.

| Verdict | Do |
| --- | --- |
| `kory` | Fix a Blocker, push and request the re-review. A Warning gets one fix cycle. |
| `ci-failure` | Fix and push. |
| `waiting-for-kory` | Request the review. Post one comment for that head. Start the waiter again. |
| `outage-draft` | Mark the PR ready. Start the waiter again. |
| `sha-changed` | Read the new head, then start again. |
| `closed` | Stop and report it. Do not reopen the PR. |
| `none` | Start the waiter again. |
| `complete` | Apply step 4. |

Contract and traps: [Waiting on a PR](references/ci-wait.md).

A helper agent can run the fix loop. Give it the gate rule, the push rules, the
one-summary rule and these stops: a finding that needs a design choice, a real
test failure it cannot explain, and a rebase conflict. On those it reports and
does not act.

## Several PRs

Ship them in order, oldest first, with PRs in the same area one after another.
Merge each green, reviewed PR as it is. On a conflict GitHub cannot resolve, stop
that PR, report it, and go on with the rest.

## Do not

- Write your own CI or review poll. The waiter is the wait.
- Push a branch before its author pass is recorded for that sha.
- Call "PR created" shipped.
- Merge with failed or pending required checks, or resolve rebase conflicts blind.
- Treat green CI as a clean review, or a waiter's `complete` as "no findings".
- Chain the review read and the merge in one command. Read the output, then merge
  in the next call. A finding can arrive seconds before the checks settle.
- Call a finding stale unless an earlier round read it. Pull all findings every
  round.
- Ship someone else's PR without being asked.

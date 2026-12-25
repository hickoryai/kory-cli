# Rebase only when needed

Shared by ship-pr and finalize-pr. `main` stands for the default branch.

A catch-up rebase starts CI and the review again and adds little. CI for a pull
request normally builds the branch merged with current `main`, and GitHub reports a
conflict by itself.

- Push with `git push --force-with-lease`.
- Rebase only for a conflict, a required CI failure that a fix on `main` resolves, or
  a rule of this repository, such as "branches must be up to date".
- Run `git fetch origin && git rebase origin/main` as its own command, then push. A
  push hook checks the branch before a combined command would run the rebase.
- Never push to a green, reviewed PR just to make it current.
- Batch review fixes into one push. A push, also a rebase, makes a new sha that needs
  its own Kory review. Request it ([Re-review](kory-source-gate.md#re-review)). Never
  push to get a review: the same sha can be reviewed again on request.
- A known flake gets `gh run rerun <run-id> --failed`. It keeps the sha and the
  review. Rerun at most twice.

## After a rebase of a reviewed head

The new sha has no gate review. Record the reviewed commit **before** the rebase:

```bash
REVIEWED_TIP=$(git rev-parse HEAD)
OLD_BASE=$(git merge-base origin/main "$REVIEWED_TIP")
```

Then show what changed. "It was only a rebase" is a claim, not a proof:

```bash
# No output: every commit has the same content.
git range-diff "$OLD_BASE..$REVIEWED_TIP" "$(git merge-base origin/main HEAD)..HEAD" \
  | grep -E '^ *[0-9]+: +[0-9a-f]+ [!<>]'
# Any output: main changed files your PR touches.
git log --oneline "$OLD_BASE..origin/main" -- <the paths your PR touches>
```

This covers the patch, not the merged result. It does not replace the review of the
new sha. Request that review, then start the ship waiter again.

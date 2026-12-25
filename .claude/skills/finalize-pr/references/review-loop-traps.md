# Review-loop traps

Read the entry that a skill points to.

## A rebase-only push still needs a review of the new sha

A push that changed no line of the diff is still a new head. A new pass over the same code
can find something new. Judge it on its merits. Request the review
([Re-review](../../ship-pr/references/kory-source-gate.md#re-review)). Never push to get one.

## Required CI is red on a file you never touched

Read the assertion first, not the file name. A test that scans the whole repository, such as
a size limit or a golden file, fails in its own file when your branch changed one of its
inputs. When the message names something you touched, the failure is yours.

Only when it names nothing you touched, check whether `main` broke:

```bash
git diff origin/main...HEAD --stat -- <failing file>   # empty: your branch never touched it
git log origin/main -3 -- <failing file>               # names the likely commit
```

Do not repair another person's work from your branch. Tell its owner, wait for the fix on
`main`, then rebase.

## A green draft can mean that nothing ran

Some repositories skip jobs while a PR is a draft. The run then looks green. Mark the PR
ready before you trust CI, and check that a new run registered on this sha. For a few
seconds the old result is the only one listed.

## Commands and queries in the diff can break before the merge

SQL, runbook commands and snippets can be right when you check them and wrong when someone
merges. Run again only the read-only part, and read the output: an empty result exits 0. A
block that writes, deletes or deploys is never a check. Hand back the exact command, so the
person who merges can run it.

## The right file on the wrong code path

A function with the right name may not be the one the caller reaches. Trace from the caller
to the handler. Do not stop at a name match.

## `gh pr …` fails on a rate limit

`gh pr …` uses the GraphQL quota. The REST quota is separate:

- Checks: `gh api repos/<owner/repo>/commits/<sha>/check-runs`.
- Reviews: the `gh api` commands in the
  [gate reference](../../ship-pr/references/kory-source-gate.md).
- `gh api rate_limit` costs nothing.

## A secret scan stops on a made-up credential

A scanner can report any address with a user and a password in it, also in a test. A later
commit does not clear it, because the scan covers every commit of the branch. Build such a
fixture from parts, keep the shape out of commit messages, and rewrite the commit that added
it.

## A review can land after `complete`

`complete` describes one moment. Read the reviews and comments again in their own call right
before the merge.

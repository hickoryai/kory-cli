# Repository and skill paths

These skills are the same in every repository. The repository's own instructions
(`AGENTS.md`, `CONTRIBUTING.md` and what they link) add its rules: branch names,
checks, push policy, PR template, ticket tracker, after-merge steps. They can add
steps. They cannot waive the review gate, a required check or authorization.

## Which copy of the scripts to run

- **A Kory Code session** (`KORY_CODE_ROOT` or `KORY_CODE_SESSION_ID` is set): run
  the ship-pr and review-pr scripts of the installed release, in
  `$KORY_CODE_ROOT/relay/current/skills/`. Never replace them with the checkout's
  copy. If they are missing, stop and say so.
- **Anywhere else**, such as Claude Code on a laptop: run the scripts in this
  skill's folder in the checkout.

`<ship-pr>` and `<review-pr>` in these skills mean those folders. Keep Git and
GitHub commands in the session checkout. A missing helper, service or permission
blocks the step that needs it. Name it. Never use another repository in its place.

## Where the gate helpers come from

The Python helpers judge the pull request, so they never run from the branch under
review.

- In Kory Code they come from the installed release.
- Elsewhere the waiter and `ship-target.sh` export `support/` with `git archive`
  from `git merge-base HEAD origin/HEAD` into a temporary folder outside the
  checkout. Nothing is fetched. A rebase picks up fixes to the gate.
- Local refs can be moved. So `origin/HEAD` must name GitHub's default branch, and
  GitHub must confirm that this branch contains the merge base. Replace refs are
  off, and each helper's hash must match the merge base.
- The export needs the skill on the default branch. The PR that first installs
  these skills has no such commit, and neither has a branch cut before it. Rebase
  that branch. Check the first install PR by hand.
- The shell scripts themselves still run from the checkout on a laptop. A PR that
  edits them runs its own edits. Review such a PR with extra care.

To read a review report on a laptop, use the same export:

```bash
d="$(mktemp -d)"
s="$(bash -c 'source "$0" && ship_support "$1" "$2"' <ship-pr>/scripts/ship-target.sh "$d" <owner/repo>)" &&
  python3 "$s/kory_head_review.py" --report <sha> reviews.json comments.json commit.json
rm -rf "$d"
```

`<support>` in these skills means that export folder, or the installed release's
`ship-pr/support` in Kory Code.

A laptop needs `git`, `gh` with a sign-in, and `python3` 3.9 or later. The review
scripts also need `node`. The shell scripts run on the bash 3.2 of macOS.

## Checks before and after a ship

1. The GitHub origin, the session's repository and the requested PR must agree.
   Read `gh repo view --json nameWithOwner,defaultBranchRef`. Use that base for new
   work, and pass `--base <default-branch>` to `review-pr/scripts/diff.mjs` when it
   is not `main`.
2. `/finalize-pr` stops at review-ready. Only an authorized ship uses `--ship` and
   merges. A role assignment or a skill never authorizes a ship or a deployment.
3. Right before the merge, run `scripts/ship-target.sh <n> <reviewed-full-sha>`.
   Stop on any failure. It checks the repository, base, branch and head, and prints
   the permitted merge method.
4. Confirm the merge. Report a release or deployment only with evidence.

## Which CI counts

GitHub's required checks for the PR. When none is reported, or every required job
was skipped, GitHub's own merge state decides: `CLEAN`, `HAS_HOOKS` or `UNSTABLE`
passes. A blocked, unknown or unreadable state does not pass. On a draft that state
can stay pending until the PR is ready. This never waives a required failure, the
Kory review of the exact head, or ship authorization.

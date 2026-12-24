# Waiting on a PR

`<ship-pr>/scripts/wait-for-pr-feedback.sh <pr>` is the wait. It exits when
something needs action on the current head. It does not wait for green CI before it
reports a finding. Start it again while the verdict says `budget exhausted`.

## Start it

Run it from the repository checkout. Arguments: `<pr>`, or `<pr> <ack>` after you
read an event. The examples below show the plain wait. Only an authorized ship puts
`--ship` before `<pr>`, which allows the confirmed-outage waiver.

### Kory Code or the kory CLI

Use the router's `background_start`, not the client's own background shell:

- `command`: `<ship-pr>/scripts/wait-for-pr-feedback.sh`, a program and not a shell
  string
- `args`: `["<pr>"]`
- `cwd`: the checkout
- `wake_on_exit`: leave it out. The default resumes you.

End the turn after you start it. The router resumes the session with the verdict.

### Claude Code on a laptop

Claude Code has no `background_start`. Use the Bash tool with
`run_in_background: true`. It resumes you when the process exits.

First look in the repository's instructions for a waiter of its own. If they name one, run
that one, because a hook there can refuse this script. Otherwise the command is the script
path itself:

```
.claude/skills/ship-pr/scripts/wait-for-pr-feedback.sh <pr>
```

- Do not put `bash` in front. A repository hook that checks PR comments can then read
  the whole script as the command and refuse it, because the script can post one.
- It runs under `/usr/bin/env bash`. The bash 3.2 of macOS is enough.
- It prints one stderr line that names the merge base its helpers came from
  (`repository.md`).

### Budget and ack

The default budget is 30 minutes. A number as the second argument changes it:
`<pr> 540 <ack>`. When a verdict names more than one event, read all of them. The next
start passes the verdict's `ack=`, so the same Warning does not wake you again. A
Blocker still does. Leave the ack out after a new push.

## The verdict line

One line on stdout, and exit 0. Progress goes to stderr. A failed setup exits 1 and
says why on stderr. `complete` does not mean "no findings".

| Verdict | Meaning | Do |
| --- | --- | --- |
| `FEEDBACK kory …` | A Blocker on this head, also from an incomplete review, or a Warning newer than the ack | Fix a Blocker and push. A Warning gets one fix cycle |
| `FEEDBACK ci-failure …` | A required check failed. `also=kory` means the same poll has review findings | Fix both in one push |
| `FEEDBACK complete … head=<sha> bar=kory` | Required CI passed and this head meets the review bar | Read the findings of that sha again. Pin the merge to it |
| `FEEDBACK complete … bar=outage-waiver` | Required CI passed, the outage was confirmed, and the PR comment that records the skip is posted | Read findings with `--outage --report`. Pin the merge to that sha |
| `FEEDBACK outage-draft …` | A confirmed outage on a draft | Mark it ready and start with `--ship` again |
| `FEEDBACK waiting-for-kory …` | CI passed. 30 minutes after the head commit there is still no gate review | Request the review with `request_review` or a PR comment that says only `@kory-source re-review`. Post one separate comment for that head, then start again. Never push to get a review. Do not merge |
| `FEEDBACK none … budget exhausted` | Nothing to act on yet | Start again with the same ack |
| `FEEDBACK sha-changed …` | The head moved during a poll or since the last one | Read the new head, then start again |
| `FEEDBACK merged …` | The PR merged | Stop |
| `FEEDBACK closed …` | The PR was closed without a merge | Stop and report it. Do not reopen it |
| `FEEDBACK error probe-broken …` | The same read failed three polls in a row | Read it the way the line says. It is not "zero findings". Do not ship |
| `FEEDBACK error outage-comment-failed …` | The record of the skipped review was not posted | Start again before you merge |
| `FEEDBACK error bad-since …` | The ack is not a UTC time | Pass the verdict's `ack=` as it was |

## Why not your own loop

- One control character in a check's output makes strict JSON parsers reject the
  whole response. A loop that reads an empty count as "pending" then waits for ever
  on a green PR.
- A run of the previous head can report success after a push. The waiter reads the
  head before and after each poll and drops the poll when it moved.
- An empty answer is a failed read, not a clean result.

## Check that CI ran on this head

"CI has passed" means nothing without the sha. After a push, a reopen or a
draft-to-ready change:

- For a few seconds the check list can hold only old, finished checks and look
  green. Wait until the new run is registered.
- Some repositories skip jobs on drafts. The skipped run looks green, and it stays
  listed on the same sha after `gh pr ready` until the new run registers.

Take a timestamp before the action, then look for a run created after it on this sha:

```bash
SHA=$(gh pr view <n> --json headRefOid -q .headRefOid)
gh run list --branch <branch> --limit 5 --json headSha,event,workflowName,status,conclusion,createdAt \
  -q '.[] | "\(.createdAt) \(.event) \(.workflowName) \(.status)/\(.conclusion // "-") \(.headSha[0:9])"'
```

No matching run means it is not registered yet.

## Rate limits

`gh pr …` uses the GraphQL quota and `gh api repos/…` the REST quota. When one runs
out, the other still works. `gh api rate_limit` costs nothing.

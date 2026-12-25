# Kory Source ship gate

The review bar is a Kory Source review of the exact final head sha. That is a
`Role: gate` review, or a review of any role rated `Confidence: 5/5` with no Blocker.
No other reviewer replaces it. CI and the author self-review stay as they are.

```
new head sha
  -> gate review of this exact sha?
       unreadable                  -> do not ship
       absent, confirmed outage    -> use the outage waiver on green required CI
       absent, head < 30 min old   -> keep waiting
       absent, head >= 30 min old  -> request it, keep waiting, say so, do not merge
       present, Blocker            -> fix, push, request the re-review, do not merge
       present, new Warning        -> one fix cycle, then report what is left
       present, clean              -> ship
  -> no gate review, but a 5/5 review of this sha with no Blocker
                                   -> ship, do not wait for a gate review
```

## What counts

Kory posts `COMMENT` reviews as `kory-source[bot]` and does not edit them. It can post
more than one for a head. The review body and each inline comment start with:

```
**Kory Source (secondary reviewer)**

Reviewed head `<full 40-character sha>`
Role: gate
```

"Secondary reviewer" is only GitHub wording. Freshness is that sha line. `commit_id`, a
short prefix or a set `line` is not the test: `line` can be empty on a live comment.

- A gate review that names this sha and has no inline comments is present and clean.
- A review of another sha does not count, and neither does its Blocker.
- An incomplete review (`Role: incomplete`) is not a gate review, so keep waiting for one. Its
  Blockers count until a later gate review of this sha.
- Only `kory-source[bot]` itself counts. Another account that quotes the label does not.
  If your deployment has its own GitHub App, set `KORY_SOURCE_APP_LOGIN` to that app's full
  login, such as `example-reviewer[bot]`. Then only that login counts.
- An opinion review, or a review with no role line, does not count unless the 5/5 rule
  applies. Do not wait for an opinion review that is still running.
- A review posted while the PR was a draft still counts after it is marked ready.

**A 5/5 review is final** for its head, whatever its role. Three things keep the wait: a
lower rating, a real Blocker in any Kory comment on that head, or a new push. It covers
only the Kory gate. It never shortens CI.

`KORY_SOURCE_MERGE_GATE` set to `0`, `false`, `no` or `off` does not clear a Blocker, end
the wait or make an unreadable read look absent. Do not set it to get past the gate.

## Severities

The badge is the first line that starts with the emoji. It is on inline comments only.
Prose that says "warning" is not a badge.

- 🛑 `Blocker — must fix before merge`. Fix it. Do not argue it away and ship. If you
  cannot fix it, stop and report.
- ⚠️ `Warning`. One fix cycle. Then report the ones left open, as a follow-up ticket when
  the repository uses them. Do not loop until there are none.
- 💡 `Suggestion` and 💬 `Nitpick`. Optional.

Two kinds of row never block, whatever their badge. The waiter does not count them and
does not wake for them:

- **A decision row.** It is in the Decisions section, or in an older comment titled
  `Contradicts a human decision`, `Extrapolates without a human approval` or
  `Contradicts what a human said`, or one that says `FYI — for the author`.
- **A finding that opens with `HUMAN ATTENTION:`**.

Apply the owner's recorded rules, fix what you can, and list the rest for your user. Do
not push only to clear such a row, and never ask a person to reply to the bot.

## The 30 minutes

They run from the head commit's committer date, not from the start of the waiter. A
missing commit time keeps the wait open. After 30 minutes with no gate review the waiter
prints `waiting-for-kory`. Request the review once for that sha ("Re-review" below). Post
this once for that sha, as its own comment, then start the waiter again:

```
🤖 Kory has not reviewed head <full sha>. This ship is waiting for a qualifying review of this head or a confirmed Kory Source outage.
```

An empty body, bad JSON, an error object or a failed page is unreadable, not absent. `[]`
is absent. Do not ship on an unreadable read.

## Re-review

There are two ways to request a review or a re-review:

- Kory Source's `request_review` MCP tool, with `repo` and `pr_number`.
- A PR comment that says only `@kory-source re-review`. Any other text in that comment
  makes it a question, not a request. An eyes reaction means the request was accepted.
  Kory Source ignores comments from bot accounts.

Never push to get a review. That includes an empty commit, a rebase and a merge of `main`.
The same sha can be reviewed again on request. Requests for the same head share a run that
is still in progress.

Kory Source also starts a review by itself when a PR is opened, pushed to or marked ready,
drafts included. That can be late or missing, so do not rely on it. After a fix batch, push
once, post one PR-level summary that starts with `🤖`, then request the re-review in a
separate comment or with the tool. Do not ask for another reviewer.

## Read it

`<support>` is explained in `repository.md`. Pin `SHA` first:

- **A `complete` verdict exists:** its `head=` value. Do not read the head again to fill it
  in: a later push would replace the commit the verdict judged.
- **The verdict has only a short `sha=`:** the full sha that starts with it.
- **No verdict yet**, as in the first read of a draft: the full sha that
  `gh pr view <n> --repo <owner/repo> --json headRefOid -q .headRefOid` prints. Copy it
  once and keep it for the whole read.

```bash
SHA=<full sha>
same_head() {
  LIVE=$(gh pr view <n> --repo <owner/repo> --json headRefOid -q .headRefOid) &&
  [ "$LIVE" = "$SHA" ]
}
same_head &&
gh api --paginate "repos/<owner/repo>/pulls/<n>/reviews" > reviews.json &&
gh api --paginate "repos/<owner/repo>/pulls/<n>/comments" > comments.json &&
gh api "repos/<owner/repo>/commits/$SHA" > commit.json &&
same_head &&
python3 <support>/kory_head_review.py --report "$SHA" reviews.json comments.json commit.json ||
{ echo "No report: the head moved or a read failed." >&2; false; }
```

The head is compared before and after the reads, so the report is about the commit it names.
Without a report the example fails. When a read failed, run it again. When the head moved,
request a review if the new head has none, then:

- **`SHA` came from a `complete` verdict:** that verdict no longer holds. Start the waiter
  again and take `head=` from its next `complete` verdict.
- **Otherwise:** pin the new full sha and start again.

A failed `gh api` is an unreadable read, even when it wrote a first page. Pass
`--incomplete` to look at what arrived. A Blocker there counts. Nothing there proves the
review clean. The first line is:

```
kory_head=present|absent|unreadable kory_blockers=N kory_warnings=N kory_wake=0|1 kory_wait=open|done kory_gate=0|1
```

Then one line per finding: `blocker path:line title`.

## Confirmed outage waiver

Only an authorized ship with `--ship` can use it. Either of these confirms an outage:

1. **Down.** Two health requests to Kory Source fail, two seconds apart. A refused or
   lost connection, a timeout or HTTP 5xx is a failure. A DNS or TLS error is not.
2. **Stalled.** The health requests do not fail, but no reviews arrive. All of these hold
   for the repository of this PR:
   - This head is at least 30 minutes old and has no gate or 5/5 review.
   - No gate or 5/5 review was posted on any PR in the last 60 minutes.
   - At least 3 open PR heads, committed in the last 12 hours, have waited 30 minutes or
     more without one.

The next gate or 5/5 review on any PR ends a stall. One missing review while other PRs get
theirs is not a stall, so keep waiting. A repository with fewer than 3 waiting PRs cannot
prove one. Missing, partial or malformed GitHub data never proves one.

In both cases the waiter then reads CI, the head and all findings again. A Blocker of any
role on that head still blocks. The author self-review of that head is still required.

On a draft it prints `outage-draft`. On a ready PR it posts one comment with the head, the
reason and the time, then prints `bar=outage-waiver`. That comment is the record of the
skip. Before the merge, read the reviews again with `--outage --report`. A gate review that
arrived gets the normal treatment.

A Kory Code install knows its service and also checks the ship authorization of the
session for that sha. Elsewhere, set `KORY_SOURCE_URL` to the address of your Kory Source
service. Without it the waiter cannot confirm that the service is down. A stall is read from
GitHub and does not need it.

## Opinion findings at merge

This step records what happened to the findings of an opinion review. It never blocks and
needs no push. Do it after `complete` with `bar=kory`, before the merge.

1. List the Blockers and Warnings of the newest opinion review of this head that have no
   line yet. Also read the PR-level comments:

   ```bash
   gh api --paginate "repos/<owner/repo>/issues/<n>/comments" > issue_comments.json &&
   python3 <support>/kory_head_review.py --opinion "$SHA" reviews.json comments.json issue_comments.json
   ```

2. `opinion_findings=0`: write nothing. `opinion_findings=unreadable`: say so in the
   report and go on.
3. Otherwise add one line per finding to the PR-level summary of this head, or to one more
   comment that starts with `🤖`. Do not reply inline.

```
<!-- kory-opinion-dispositions head=<full 40-character sha> -->
- Declined `src/app.py:614`: `Restore the delete lock`. The server already refuses every case.
- Fixed `src/rules.py:547`: `Rule skips unequal lengths`. The unequal branch now runs first.
- Deferred `tests/test_rules.py:601`: `Test allows the held line`. <ticket URL>
<!-- /kory-opinion-dispositions -->
```

A script reads this format, and only in comments of an owner, member or collaborator of the
repository. Each line is `- `, then `Fixed`, `Declined` or `Deferred`, then
the `path:line` in backticks as the list printed it, then `: `, then the whole title in
backticks, then `.` and the note. Use `(no path)` or `(no title)` when the list prints that.

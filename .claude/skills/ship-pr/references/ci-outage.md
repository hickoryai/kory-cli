# CI that is not a code failure

Read this before you treat a red or stuck check as your bug.

## `cancelled` or `queued`

Neither says anything about your code. Two real causes:

- The workflow replaced the run with a newer one (`concurrency: cancel-in-progress`).
  Look for a newer run in the same group.
- GitHub Actions is degraded. Several unrelated runs stuck at once is the sign.

```bash
curl -s https://www.githubstatus.com/api/v2/components.json \
  | python3 -c "import json,sys;print(next(c['status'] for c in json.load(sys.stdin)['components'] if c['name']=='Actions'))"
curl -s https://www.githubstatus.com/api/v2/incidents/unresolved.json \
  | python3 -c "import json,sys;[print(x['status'], x['name'], x['created_at']) for x in json.load(sys.stdin)['incidents']]"
```

During a major outage a rerun, a cancel and a new push can all fail to create a run.
A required check with no run on the head can never turn green, so nothing you do to
the branch helps. Wait for the incident to end, then push or rerun. The Kory review is
not an Actions check, so it can still arrive. The Kory Source outage waiver never
skips required CI.

## A step that is `in_progress` for hours

That is a lost runner, not a slow test. Compare the same job on another recent PR,
then read the job's steps:

```bash
gh api repos/<owner/repo>/actions/jobs/<job-id> --jq '.steps[] | "\(.status) \(.name)"'
```

One step stuck for hours while the same job elsewhere takes minutes means a dead
runner. Cancel the run and rerun it, or push when you have a real fix anyway.

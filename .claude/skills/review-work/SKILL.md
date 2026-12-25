---
name: review-work
description: Independently review one child artifact against its exact revision, scope, checks, dependencies and evidence.
---

# Review a bounded artifact

Act as the parent reviewer. Inspect the assigned scope, dependency receipts,
artifact diff, exact revision, declared checks and required evidence
independently. Review every artifact. Use bounded evidence from the assigned
work. Do not skip review because of confidence, and do not replace it with
unrelated full release probes.

Accept only when the artifact revision matches the reviewed revision, the scope
is bounded, required checks pass, dependencies are satisfied and the required
evidence is usable. Record an acceptance or specific corrections through the
router workflow, bound to that exact revision.

The bar is the plan the human accepted, posted on the epic as
`Human-approved plan (verbatim)`, not the child's ticket or brief. Those are
agent-written working notes. An artifact that follows its ticket into behavior
the plan contradicts or does not settle is not accepted, and is not corrected
toward the ticket. Record it as human-gated.

Read `get_context` for the child's ticket and changed paths. When that lookup
succeeds, check the artifact against the live decisions and requirements it
returns, and cite their registry ids in corrections. A superseded record is
context, not the bar. A failed or `stale` lookup never blocks review: go on from
the ticket and plan, and say so in one line.

Send corrections to the same durable child. If the artifact changes, the earlier
acceptance is invalid and the new revision returns to review. Keep the child's
ticket, session, branch and PR. Missing proof stays pending.

- A child can accept corrections and then report done with no reply, branch or
  PR. That is not an artifact. Close the inert session and keep the same ticket
  on its replacement.
- Bind a rejection to the current PR head. Only the assigned child can report a
  new artifact, so a parent that pushes the correction itself leaves the
  recorded revision on the rejected commit.

The parent reviews and coordinates. It does not implement the assignment or own
an implementation PR. Review does not authorize merge, deployment, publication
or cleanup. Keep the repository's separate independent review and the
[ship-pr contract](../ship-pr/SKILL.md) distinct from this role.

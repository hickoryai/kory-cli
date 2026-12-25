---
name: integrate-plan
description: Integrate accepted work by verifying exact revisions, dependencies, completion evidence and honest dispositions.
---

# Integrate and reconcile the whole plan

Act as the parent coordinator after child review and repository completion. Run
repeatedly as children finish. Verify the exact candidate revision, the review
receipt, dependency satisfaction and every required integration proof. Reject
stale evidence or missing authorization. If finishing changes the reviewed
artifact, return it to review before integration.

Verify the shipped outcome and dependency result through the repository's
existing workflow. Do not create an aggregate implementation PR. The EPIC parent
owns coordination and review, and has no implementation PR. Use bounded release
work only when repository policy requires it. The finish role is the
[ship-pr skill](../ship-pr/SKILL.md). Its human merge gate and the repository's
deployment gates stay in force.

Before any question to the human, human-gated item or answer to a child, run
the [investigate skill](../investigate/SKILL.md) on it in the same turn and add
its `Investigated:` line. A host can block the action without that line.

Read `get_context` for each integrated ticket. When that lookup succeeds, a
requirement without recorded verification evidence stays pending. A merged PR
does not prove verification. A failed or `stale` lookup never blocks
integration: leave requirements on their ticket state, say so in one line, and
go on.

Reconcile every admitted assignment, same-child correction, pending input,
blocked or watching result, wake acknowledgement, custody receipt and required
integration evidence before you declare the plan complete. Refill eligible
authorized work while admitted work remains. An empty runnable queue does not
prove completion.

Record the revision-bound integration and disposition through the router
workflow. A mode, model message, roadmap edit, monitor event or role mapping
never grants merge, deployment, publication or cleanup authority.

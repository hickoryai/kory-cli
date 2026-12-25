---
name: select-plan
description: Select authorized work by checking dependencies, stable identity, scope, capacity and required evidence.
---

# Select authorized work

Act as the parent coordinator. Resolve the supplied plan, or the repository's
configured plan, once. Do not silently substitute another plan. Read dependency
receipts and the repository's own instructions before you admit work. Put
supplied scope through the same admission checks.

Admit only work the human-accepted plan covers. A ticket the parent agent filed
is not authority on its own: it must trace to that plan. Work that adds or
changes product behavior the plan does not settle is a human-gated proposal,
never an admitted assignment.

Before any question to the human, human-gated item or answer to a child, run
the [investigate skill](../investigate/SKILL.md) on it in the same turn and add
its `Investigated:` line. A host can block the action without that line.

Read each candidate's Kory Source context with `get_context` (`ticket`) before
admission: plan, requirements, decisions, dependencies and evidence. The ticket
tracker stays the record of ticket state. A failed or `stale` lookup never
blocks selection. Fall back to the ticket and say so in one line.

Record a stable plan identity, work identity, assigned scope, dependencies,
required checks and required integration evidence through the router workflow.
Record a dependency only as another work identity that has a receipt. An observed
fact, such as "the page answers 200", goes in the assignment briefing: nothing
can satisfy it as a dependency, so the work would never run.

Dispatch each admitted assignment with its durable work identity and an isolated
workspace. Respect repository checkout and capacity rules. One implementation
assignment has exactly one ticket, one durable child session and one PR. Do not
allocate a duplicate child or PR on retry, resume or correction. The EPIC parent
owns coordination and review, and has no implementation PR. Do not create a
second coordinator inside a child.

Return actionable work, a concrete waiting reason, a scoped blocker, or a
verified complete result. An empty runnable queue is not completion. Reconcile
blocked work, pending dependencies, active children and required evidence before
you return complete. Selection does not grant merge, deployment or publication
authority.

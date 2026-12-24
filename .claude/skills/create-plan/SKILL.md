---
name: create-plan
description: Create or refine an implementation plan while preserving ticket binding, recorded decisions and the handoff contract.
---

# Create or refine the whole plan

Act as the parent planner. Read the request, the repository's own instructions
and the existing ticket before you write or revise the plan. Preserve the
original requirements, decisions, dependencies, scope and required checks.

## Read and record decisions

Read registry context with `get_context` for the ticket and affected paths. Use
approved decisions as references and keep their registry ids. Record a new
decision that changes behavior with `put_decision`, naming the current session
and branch. Give it a clear `plain_title` and `plain_summary`, its `repo`, and
the `anchors` and `concepts` it governs.

Recording is best effort. On a failed write, say so in one line, keep the
decision text in the chat reply, never in a PR body, and go on without retry
loops or an approval question. A failed lookup also never blocks planning or
edits. A real conflict with a recorded human decision is not such a failure:
stop, quote both texts, and ask the person.

## Bind the ticket

Bind an existing ticket only when the human asked to work on it. A ticket the
human cites as background, asks you to read, or asks you to replace is not the
plan's ticket. Create a ticket only when none captures the plan. Follow the
repository's tracker rules. For Linear, use the [Linear skill](../linear/SKILL.md).

## Settle the UX first

When the plan adds or changes a screen or flow that users see, settle the UX
before you offer the handoff. When unsure, treat the plan as user-facing. Ask
the human two to four pointed UX questions, each with your recommended pick.
Then ask one more question with the options `Mock it first` and
`Plan as written`. Recommend `Mock it first` when the plan adds a new screen or
flow, including a new flow on an existing screen. Recommend `Plan as written`
only when it changes what already exists. On `Mock it first`, show a
self-contained mock, iterate on it with the human, and fold the answers into the
plan. The mock is the human's choice, never a gate. These questions are not the
handoff and never use its labels.

## Check the plan before the offer

A shared hook refuses a `Create EPIC` offer until Kory Source checked the exact
plan text and found nothing. Check each ticket text the same way before you file it.

1. Write the plan to a Markdown file. Name its full path in the handoff question,
   so the hook reads the same text the check read.
2. Call `check_text_decisions` with that text, `kind: "plan"` and `ticket` set to
   the plan's ticket. Without `ticket` the check cannot finish. Answer its work
   items, then finish with `complete_text_decision_check`.
3. The check is clean only with `status=ran`, `complete=true`, every decision
   compared (`checked` equals a `total` above zero), `chain_trusted=true`, a
   `scope` that ran, no finding and no further page. `not_run` is unchecked,
   never a pass.
4. On a finding, fix the text and check it again, or ask the person a question
   that names both sides. That question does not offer `Create EPIC`.
5. If the check cannot run or finish, show the person the full plan and every
   ticket body in one structured question, each marked `Not checked`. The hook's
   refusal gives the exact form. File only what the person picked there.

## Check your own plan

Do this when you report a plan to a coordinator or an owner instead of asking the
handoff question, such as at a plan checkpoint.

1. Write the exact plan to a Markdown file. Call `check_text_decisions` with that
   text, `kind: "plan"` and `ticket` set to its ticket.
2. Give each `pending_work` prompt to a separate delegate, unchanged. Never judge
   your own plan. The shared hook names a private file that holds the prompt:
   tell the delegate to read that whole file, do only what it says, and return
   only the JSON. With no file named, pass the prompt itself.
3. Use the delegate tool your instructions allow: the router's `delegate_task`
   where it is offered, else the client's own subagent. Do not start another agent
   CLI to get one.
4. Send the answer with `complete_text_decision_check` and go on with the next
   prompt. Pass a `fault` on to the delegate. Wait for each delegate in the same
   turn, because the file is deleted when your turn ends.
5. Start the report with one of these lines. Give the counts the check returned.
   - `Plan check: clean, 12 of 12 decisions compared`, only for a check that is
     clean as step 3 of the section above says.
   - `Plan check: findings, 12 of 12 decisions compared`
   - `Plan check: not checked, none compared: <reason>`. Use it when there is no
     delegate, or the check cannot run or finish. Name the real reason. Give the
     counts instead of `none compared` when some were compared.
6. Fix a finding and check the new text. List each one that is left: the plan's
   own clause, then the decision as `[<plain_title>](<url>)` with its
   `plain_summary`, from `get_live_decisions` with its `ids`. Without a `url`, give
   the title alone. Never quote `decision_clause` or any other stored wording.
7. Put the plan last, under the heading `## Plan to approve`, exactly as checked.
   If the report is too long, shorten the plan and check it again. Do not drop a
   finding.
8. Write the request to a file and send it with `curl -d @<file>`, so that the
   hook can read it.

The hook tells you when the line is missing or is not what the check said. It
refuses nothing here. Whoever approves the plan settles the findings. Kory Source
cannot prove who judged a prompt, so say so if anything but a separate delegate did.

## Hand off

Put a new inline plan or addition under the Markdown heading `Plan to approve`.
Use that heading only for the plan itself. For a plan in a file, link the file
on the handoff question.

Use these labels exactly. Kory Code reads them:

- `Create EPIC`
- `File EPIC tickets only`
- `Proceed with implementation`
- `Refine the plan`

Offer `Create EPIC`, `File EPIC tickets only` and `Refine the plan` when the
plan needs two or more PRs across any repositories. Each child owns one PR. Link
dependencies in merge order with the tracker's blocking relation. List the
children in the `Create EPIC` preview as numbered lines that end in
`— 1 <repo> PR`.

Offer `Proceed with implementation` and `Refine the plan` for one PR. When that
PR belongs to another repository, move there before the first edit. In Kory Code
that is `POST /api/agent/repository {"repo": "<name>"}`, which the relay refuses
once implementation has started. A session works in one repository at a time.

Never offer both implementation choices together. The accepted choice does not
grant merge, deployment or publication authority.

An explicit bounded request already decides the scope of one ticket and one PR
in this repository. State assumptions and a brief plan. Do not ask the human to
approve that same plan. The handoff is a structured choice, not a second review
of the text. Offer it once, and not again after it is accepted. Ask when product
behavior is unresolved, the scope is broader than one PR, or a protected
architecture choice is open. Do not write application files during planning to
avoid the handoff, and do not change router authorization state.

## Authority

Before any question to the human, human-gated item or answer to a child, run
the [investigate skill](../investigate/SKILL.md) on it in the same turn and add
its `Investigated:` line. A host can block the action without that line.

After an EPIC handoff, the plan the human accepted is the only authority. Kory
Code posts it verbatim on the epic as `Human-approved plan (verbatim)`. Do not
rewrite the epic description afterward. Child tickets the parent files are
agent-written working notes, never approval. A child ticket can contradict the
plan or add a decision nobody made. A product decision the plan does not settle
goes back to the human.

Built infrastructure stays on. The absence of a written rule about a feature is
never a reason to turn it off. A plan that turns off, removes, bypasses or
routes around a built system cites the live owner-authored decision that allows
it by its `dec_` id. Without one, the step goes to the owner. Agent records and
coordinator answers never count.

The parent coordinates and reviews bounded child evidence after an EPIC handoff.
It does not take an implementation assignment or own an implementation PR.
Record the plan through the router's workflow state when the host has one. A
planning command can resume after implementation starts and does not cancel
assigned children.

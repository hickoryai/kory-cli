---
name: investigate
description: Answer a plain question from Kory Source decisions, including what still holds and what was superseded. Use for /investigate, "how does X work", "why doesn't Y", or "tell me about X". Also the review mode that lists decision contradictions for a frozen pull request diff.
metadata:
  argument-hint: "<question>"
---

# Investigate

Answer one plain question from Kory Source and this checkout's code.

Read only. Never call `put_decision`, `supersede_decision`, `link_anchor`, `resolve_conflict`, `put_work`, `link_work`, or any approve or import tool.

The text after `/investigate` is the question. If it names no topic, stop and ask what to look up. Do not guess a topic.

## 1. Choose the search words

Drop these words: how, does, do, did, the, a, an, why, doesn't, don't, isn't, is, are, tell, me, about, work, works, use, using, of, to, for, in, on, and, or, what, when, where, not.

Use all remaining words in one query. The search matches any word and ranks by how many distinct words match.

Also write `intent`: one sentence on what you are about to do. Keep words such as "not" and "why".

When the words can name two features, keep both. Do not drop one in silence.

`repo` is:

```bash
gh repo view --json nameWithOwner -q .nameWithOwner
```

## 2. Find the code

From the repository root, search the checkout for those words. Skip lockfiles and generated files.

Keep at most 8 paths and 8 symbols that implement the feature. A symbol is a function, type, or method. Say if there were more.

This search is the code. It is not a decision.

## 3. Find records

Search in two steps. For decision history, use `kind` `decision` and omit `work`. The separate `work=true` filter searches tickets.

1. Call `get_live_decisions` with `query`, `intent`, `repo`, `kind` `decision`, and `limit` 10. Omit `status`, `path`, and `symbol`. The answer is short rows: id, plain title, plain summary, who recorded it, date, status, replaced-by, and maybe `url`. Rows from this session come first, then human-authored ones. `owner_said` lists the human's own statements in this session that share the query's words. Read them first: what the human said outranks every record.
2. Call `get_live_decisions` with `ids` set to the rows whose title or summary bears on the question. That returns the full groups, history, and supersedes links. Fetch only those ids.

When every row on the page is relevant and `has_more` is true, repeat step 1 with a larger `limit`, up to 100. If it still says `has_more` at 100, name the incomplete search in **Gaps**. Use `detail="full"` (whole records) only when short rows cannot answer.

A call that errors or times out is a gap. Say the registry could not be read. Do not fill the gap from memory or fetch a chain for every hit.

Ignore `kind` `work`. A ticket plan is not a decision. If only work records match, say that in Gaps. Do not retell them as history.

Keep a group from step 2 when its representative text answers the question. Use the representative text once and keep all member ids, statuses, authors, and links. Combine groups with the same `text_hash` across searches and count each id once. Keep relevant history rows by id. If the records describe different features, keep them in separate groups. Keep every relevant group.

## 4. Ask with the code anchors

Call `ask_source_question` with the question, `repo`, the paths, and the symbols. It returns the verdict, the narrative, and the cited ids. Fetch cited ids you need with `get_live_decisions` `ids`. Pass `detail="full"` only when you need its exact quotes and graph.

Use citations from a `decision_history` answer whose `verdict` is `history`. Add those records to the matching group when they answer the question.

`needs_context` and `insufficient_evidence` are gaps. They do not erase records from step 3.

Do not pass `as_of_commit`. That argument does not describe the past.

## 5. Read supersedes links

Use `history` and the `supersedes` and `superseded_by` links on members and history rows. A `proposed` link has no effect on the older record. Use `active` links for the authorization check below.

A `superseded` row with no active replacement link was superseded. Say the response named no active replacement. A link can name a record outside the returned groups and history. Name it as a record with missing details. Link it only when the response gives its `url`. Do not infer authority from an id.

Date citations from `decided_at` on the matching member or history row. Call `get_decision_chain` only for a relevant citation id absent from the live response. Its links follow `supersedes` only.

## Logical analysis

Run this on every investigation, after reading the live groups, history, and links. Question mode and review mode both run it.

An `active` `supersedes` link points from the later record to the earlier one. `superseded_by` points back. Check the linked members' own authority, even when their group's representative has a different author.

That override resolves the earlier record only when the override is authorized.

- The earlier record is an agent decision. A later human decision or a later agent decision resolves it.
- The earlier record is a human decision. Only a later human decision resolves it.

A human decision has `author_kind` `human` and `authority_tier` `explicit_human`.

An agent decision has `author_kind` `agent` or `authority_tier` `bot_proposal`.

A record that is neither a human decision nor an agent decision is unknown. Say its `author_kind` and `authority_tier`. Do not call it a human decision. It cannot resolve a human decision.

A record whose author is `linear-import`, and whose text contains `Kory Code provenance: agent-authored`, is an agent decision. Do not treat that record as a human decision.

When a ticket, a session, a pull request, or a question pick shows that a person asked for the behavior, that ask is the person's decision. Record that person as its maker. The agent that wrote the ask down is the recorder. The agent record stays an agent decision. Do not emit `extrapolates` or `contradicted-without-approval` for that person's ask.

A pick the relay or an agent gave is not a person's ask. An answer marked as the relay's or an agent's is that kind of pick. So is an `Unattended decision` comment. Treat it as an agent record.

A merged pull request does not approve a change to a human decision. `basis` `merged_pr` does not make an agent record a human decision. The who-bullet for `merged_pr` still stands.

An authorized override resolves the earlier record. The earlier record is history. It is not a live constraint. It is not a conflict.

When an agent record, a record by an unknown author, or the frozen diff narrows, widens, or reverses a human decision, and no human decision resolves it, the human decision still holds. This is an unresolved contradiction. Otherwise it is not a contradiction.

The frozen diff can narrow, widen, or reverse a human decision. That is the same unresolved contradiction when no human decision resolves it. An agent record is not required. The diff clause is the later clause.

An extrapolation is something the frozen diff or an agent record introduces that no human decision asked for or approved. It is a new concept, mechanism, file or store of record, workflow, rule, or user-visible behavior.

An implementation detail that carries out an approved human decision is not an extrapolation.

An agent ticket, an agent record, and a merged pull request are not a human decision. A later human decision resolves the extrapolation.

Relations, and no others:

- `narrows`: the later text restricts the earlier text to fewer cases or users.
- `widens`: the later text extends the earlier text to more cases or users.
- `reverses`: the later text requires the opposite of the earlier text.
- `extrapolates`: the frozen diff or an agent record introduces a new concept, mechanism, file or store of record, workflow, rule, or user-visible behavior that no human decision asked for or approved.
- `none`: the texts are compatible or about different things.

Quote the exact clause from each side. Do not paraphrase.

In review mode, `explain_pr_decisions` adds a verdict for each decision. Apply the same authorization rule to that verdict.

- `confirmed_supersession` with an authorized override is a resolution.
- `confirmed_supersession` of a human decision follows one rule. When this diff contains the resolving human decision, the later row is `changed-with-approval` and the earlier row is `implicitly-superseded`. When a past human decision already resolved an earlier record, and this diff does not contain that resolution, put that past override in `chain` only. When an agent record, an unknown author, or the frozen diff narrows, widens, or reverses the decision still in effect, and no human decision resolves that change, the verdict is `contradicted-without-approval`. Keep that row even if a past human resolution is outside this diff. Emit `compatible` only when `relation` is `none` or `explain_pr_decisions` says `compatible`, and the row is not an unapproved extrapolation. An unapproved extrapolation is `extrapolates` even when `explain_pr_decisions` says `compatible`. An extrapolation that a later human decision approved is `changed-with-approval` even when `explain_pr_decisions` says `compatible`. Do not also emit `compatible`. Do not emit both verdicts for the same row. Emit `insufficient-evidence` when the relation cannot be supported.
- `proposed_supersession` does not resolve a human decision.
- `conflict` against a human decision, with no human approval, is an unresolved contradiction.
- `compatible` is not a change.
- `no_supported_override_found` is not a resolution. Compare the texts. A narrow, widen, or reverse of a human decision is an unresolved contradiction.
- `insufficient_evidence` is a gap. Do not invent a resolution.

## 6. Write the answer

Follow the repository's own writing rules when it has them.

One idea per sentence. At most about 20 words. Active voice. No semicolons. No stacked dashes or parentheses.

Use this order.

1. **Today.** Two or three sentences on what the feature does now. Use the code and records that still hold. A record still holds when it is in effect after the logical analysis. An authorized later decision means the earlier record does not hold. An unresolved contradiction means the human record still holds.
2. **How it got this way.** Oldest first. One group per feature when step 3 split them.
3. **Code.** The paths and symbols from step 2.
4. **Gaps.** What you could not find.

Convert `decided_at` from unix seconds with a date library. Show the calendar date in the user's time zone. Use UTC when you do not know it, and say so.

Each timeline entry is separate sentences:

- The date, who, and whether it still holds.
- What the record says, in plain words. When `status` is `approved`, say what they decided. When `status` is `proposed`, say what was proposed and that it does not hold. Never say anyone decided a proposal. Quote only a short clause when the wording is the decision.
- The record as a titled link: `[<plain_title, else title>](<url>)`. Copy the row's `url`. Without one, give the title alone. Never a bare id.
- The source link, copied from `source_url`.

For a duplicate group, give the text once and list the copy count and authors. Use the title to describe a history row when its full text is unavailable.

Who:

- `author_kind` `human` and `authority_tier` `explicit_human` is a person. Use `decided_by` when it is a name or email.
- `author_kind` `agent`, or `authority_tier` `bot_proposal`, is an agent. Say an agent inferred it. Never call it a human decision.
- Any other `author_kind` or `authority_tier` is unknown. Say the values. Do not call it a person. Do not call it an agent.
- `basis` `repository_analysis` is an inference from the repository. Say that, even when a person is named.
- `basis` `merged_pr` and `status` `approved` means an agent proposed it and a merged pull request approved it. Say both facts. When `status` is `proposed`, do not say a merged pull request approved it.
- `status` `proposed` is a proposal. It does not go in **Today**. Do not say anyone decided it.
- `status` `rejected` was rejected. `status` `retired` was retired. `status` `superseded` was superseded.

A `session:` source is a coding-agent session. A Linear URL is a ticket. A GitHub URL is a file or a pull request.

If step 3 and step 4 find no decision, keep the four sections above. Under **How it got this way**, write this sentence and the query words:

> Kory Source has no decision for this question. I did not invent a history.

Still write **Today**, **Code**, and **Gaps**. Label any code sentence as code. Do not call it a decision.

When only work records matched, that sentence says so. Do not summarize them.

A question that assumes a fact the code contradicts gets that correction in **Today**. Do not repeat the assumption as a finding.

After the timeline, still under **How it got this way**, write the logical analysis in plain sentences.

- An authorized override: the date, who, and that the later decision resolved the earlier one. The earlier one is history.
- An unresolved contradiction: the human decision as a titled link, the verbatim human clause, the verbatim later clause, and who wrote the later clause. Say no human approved it. Say the human decision still holds.
- An unresolved extrapolation: name the agent record. Say no human decision asked for it or approved it. Say it is an extrapolation nobody approved. A merged pull request is not that approval. Do not say this for an implementation detail that carries out an approved human decision. Do not say this for a person's ask. Name that person as the maker. Name the agent as the recorder.
- A resolved extrapolation: name the agent record and the later human decision that approved it. Say that human decision resolved it. A merged pull request is not that approval.
- No overrides, no contradictions, and no extrapolations: write this sentence. `No decision changes.`

When the fixed no-history sentence is used, write `No decision changes.` after it. Do not replace the fixed sentence.

## Asking the owner afterwards

An investigation often comes before a question to the owner. When the answer would set, change or supersede a decision, give the question the header `Decision`. Kory Code never answers that question for the owner. Wait for the owner, however long that takes.

## Review mode

Enter this mode when the caller says `mode: review`.

Do not write **Today**, **How it got this way**, **Code**, or **Gaps**. Return one JSON object and no other prose.

Input:

- `repo`
- `pr_number` when the diff is a pull request
- `base` sha
- `head` sha
- changed paths
- symbols in those hunks
- concepts those symbols use
- the pull request title
- the pull request body

The head is frozen.

Read:

1. When `pr_number` is present, call `explain_pr_decisions` with `repo`, `pr_number`, and `expected_head_sha` set to the frozen head. When `pr_number` is absent, skip that call.
2. Call `get_context` with `repo`, the paths, the symbols, and the concepts. Do not pass `work_id` or `ticket`. Do not cap the items.
3. Call `search_decisions` with `kind` `decision`, `repo`, and each concept, and `limit` 100. Its short rows give the ids. Do not pass `path` or `symbol` on these calls. A concept match counts. A path match from `get_context` counts.
4. Collect every id from those calls. Call `get_live_decisions` once with `ids`. Use its groups, history, and links. For omitted ids, keep the evidence already returned by `get_context` or search. Treat their missing links as an evidence gap.
5. Run the logical analysis. Compare the frozen diff with each decision still in effect. The new text is the diff. The decision text is its `title`, `summary`, and `body`.

One row per decision this diff touches. Put older ids in `chain`. An override this diff does not contain is not a row. Include an unresolved contradiction, including one whose later clause is the diff. Include a compatible decision the diff touches. Include the earlier record only when this diff is the override that resolved it. Include an extrapolation even when `decision_id` is empty. Do not cap the rows.

Fields:

- `decision_id`
- `status`
- `chain` — ids, oldest first
- `author_kind` — `human`, `agent`, or `unknown` after the logical-analysis test. On an extrapolation row, set `author_kind` from the logical-analysis test on the extrapolating record. That record is `agent`, including a linear-import record whose text says `Kory Code provenance: agent-authored`. When only the frozen diff introduces the behavior, `author_kind` is `unknown`. On a `changed-with-approval` extrapolation row only, still run that test on the approving human decision. Do not copy that classification onto the extrapolation row. When a ticket, a session, a pull request, or a question pick shows that a person asked for the behavior, the row for that ask has `author_kind` `human` and `authority_tier` `explicit_human`. `approver` is that person when a name or email is known. The agent record keeps `author_kind` `agent`.
- `authority_tier`
- `relation` — `narrows`, `widens`, `reverses`, `extrapolates`, or `none`
- `verdict` — `contradicted-without-approval`, `extrapolates`, `changed-with-approval`, `implicitly-superseded`, `compatible`, or `insufficient-evidence`
- `human_clause` — verbatim. On an extrapolation row it cites the human decision and does not make the row a human decision. Empty when no human decision is cited.
- `pr_clause` — verbatim diff clause. Empty only when `relation` is `none`.
- `file_anchor` — the path, or the path and the symbol
- `approval` — `human` or `none`
- `approver` — the field after `approval`. Use `decided_by` when `approval` is `human` and that value is a name or email. Otherwise empty.
- `source_url`
- `behavior` — one or two plain sentences on what a person sees change. Describe behavior. Never paste rule, skill, or code text. Rows about the same behavior change use the same sentence, so the printer merges them into one note.
- `requested` — `true` when a ticket, a session, a pull request, or a question pick shows that a person asked for this behavior. Otherwise `false`.
- `earlier` — the earlier decision on a `contradicted-without-approval` row: `person` (a name, or `the coding agent, not a person` for an agent record), `date` (`YYYY-MM-DD`), `source` (`Kory Code`, `Linear`, or `GitHub`), `quote` (a short verbatim quote), and `url` (a link to that source, not to a registry object).
- `chosen_by` — who chose this pull request's version: `kind` (`person` or `agent`), `person` and `date` and `url` for a person, `model` for the coding agent.
- `closest_request` — on an extrapolation row, the closest thing a person asked for, with the same fields as `earlier`. Omit it when there is none.

Read [Review verdicts](references/review-verdicts.md) before assigning verdicts or setting `decision_changes`.

When the registry cannot be read, return `registry` `unreachable`, `rows` empty, and `summary` `Decisions were not checked.` Do not fill rows from memory.

```json
{
  "mode": "review",
  "repo": "owner/name",
  "base": "<sha>",
  "head": "<sha>",
  "registry": "ok",
  "decision_changes": false,
  "summary": "No decision changes",
  "rows": []
}
```

This JSON is the contract for the review-pr Decisions summary. review-pr does not cap these rows. It prints a `contradicted-without-approval` row and an `extrapolates` row as plain-language notes in the Decisions section only. Findings stay empty. They have no severity badge. They are not blockers. They do not need approval. The coding agent tells its user about them. The agent does not wait. A `changed-with-approval` row is a recorded change. An `implicitly-superseded` row is history. A `compatible` row is not a change.

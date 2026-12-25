# Approved decisions

Read this before you look for defects. The body lines are in `posting.md`.

## Review mode

Do not call `get_context`. Do not call `explain_pr_decisions`. Do not compare decisions in this skill. Do not cap the number of decisions. There is no cap.

The investigate skill owns the history. Find that pack the same way this pack is found. Read its `## Review mode` section and follow it for this frozen diff.

Pass `mode: review`. Pass `repo`, the pull request number when the diff has one, the frozen base sha, the frozen `headSha`, the changed paths, the symbols, the concepts, the pull request title, and the pull request body.

`repo` is the diff script's `repo`. When that is null, use `gh repo view --json nameWithOwner -q .nameWithOwner`.

`paths` are the changed files. `symbols` are the functions, types, and methods those hunks define or call. `concepts` are the domain names those symbols use. A concept match is a topic match. It counts the same as a code anchor.

The mode returns one JSON object and no prose. Paste that object into the pack script below. Do not add, drop, or rewrite a row.

The object has `mode`, `repo`, `base`, `head`, `registry`, `decision_changes`, `summary`, and `rows`.

Each row has `decision_id`, `status`, `chain`, `author_kind`, `authority_tier`, `relation`, `verdict`, `human_clause`, `pr_clause`, `file_anchor`, `approval`, `approver`, and `source_url`.

A row also has the note fields `behavior`, `requested`, `earlier`, `chosen_by`, and `closest_request`. `behavior` is one plain sentence about what a person sees change. `requested` is true when a person asked for the behavior. `earlier` and `closest_request` each have `person`, `date`, `source`, `quote`, and `url`. `chosen_by` has `kind` (`person` or `agent`), `person`, `model`, `date`, and `url`. The printer reads only these fields and `verdict`, `approval`, `human_clause`, `source_url`, and `author_kind` as fallbacks.

`relation` is `narrows`, `widens`, `reverses`, `extrapolates`, or `none`.

`verdict` is `contradicted-without-approval`, `extrapolates`, `changed-with-approval`, `implicitly-superseded`, `compatible`, or `insufficient-evidence`.

`file_anchor` is the path, or the path and the symbol. It is not a path and a line.

The mode already resolved the history. Do not resolve it again.

- Only a human can narrow, widen, or reverse a human decision.
- A later human decision replaces an earlier human decision. That later row is `changed-with-approval`. The earlier row is `implicitly-superseded`.
- A later human or agent decision replaces an earlier agent decision. The replaced row is `implicitly-superseded`. It is history.
- An agent statement, an unknown author, or this frozen diff that narrows, widens, or reverses a human decision with no human resolution is `contradicted-without-approval`. An agent record is not required. The diff clause is `pr_clause`.
- A new concept, mechanism, file or store of record, workflow, rule, or user-visible behavior that no human decision asked for or approved is `extrapolates`. `relation` is `extrapolates`. `pr_clause` is that new text. `decision_id` is the nearest human decision the change claims to serve. It may be empty. When `decision_id` is empty, `human_clause` is empty. When `decision_id` is set, `human_clause` is that decision's verbatim text. `approval` is `none`. This verdict wins over `compatible`, even when `explain_pr_decisions` says `compatible`. The mode does not emit both verdicts for the same row. The mode does not use this verdict for an implementation detail that carries out an approved human decision.
- An extrapolation that a later human decision approved is `changed-with-approval`, not `compatible`. This holds even when `explain_pr_decisions` says `compatible`. `relation` is `extrapolates`. `decision_id` is that approving decision. `approval` is `human`. `approver` is a name or email when one is present. Otherwise `approver` is empty. `human_clause` cites that decision and does not make the row a human decision. `pr_clause` is the new text. The row is not a finding.
- `author` `linear-import` and the sentence `Kory Code provenance: agent-authored` are not a human decision. The mode applies that rule. The agent that wrote a person's ask down is the recorder. When a ticket, a session, a pull request, or a question pick shows that a person asked for the behavior, that person is the maker. Record that person decision with that person as its maker. Do not emit `extrapolates` or `contradicted-without-approval` for that person's ask.
- A merge does not approve a change and does not supersede a decision. `basis` of `merged_pr` is not approval. A `proposed_supersession` is not approval. The mode maps `confirmed_supersession` only when the override is authorized. An agent ticket, an agent record, and a merged pull request are not a human decision.
- A `compatible` row is not a change. Do not use `compatible` for an unapproved extrapolation. An `insufficient-evidence` row is not a change. Do not guess a relation.
- An `implicitly-superseded` row is history. An agent decision change is not a finding.
- `decision_changes` is true only for `contradicted-without-approval`, `extrapolates`, `changed-with-approval`, or `implicitly-superseded` on this diff. A past override that this diff does not contain stays in `chain` only.

When `head` is not this pass's frozen head sha, the check did not run. Do not paste the object. Print the unchecked line from `posting.md`. The self-review pass prints that line in chat, not in its body.

## Switch-off note

Built infrastructure stays on. Look in this pass's frozen diff for a deleted workflow, hook rule or monitor, a removed scheduled job or hook registration, or a flag turned off. When the repository's instructions name a detector for this, run it on the same range. When you find one and no row above shows a live `explicit_human` decision that approves it, print one note in the Decisions section. An id whose row is agent-authored does not approve it.

```
ℹ️ Switch-off note (for information, does not block)
What this PR switches off: <each finding, in plain words>
Owner approval: none found.
```

The note never blocks.

## Notes

The printer turns rows into short plain-language notes. A person reads a note without knowing how the review works. Notes are for information. They never block a merge. They are not review comments. They have no severity badge. Findings stay empty. The coding agent tells its user about the notes before it merges. The agent does not wait. The filter in `rubric.md` does not drop a note, lower it, or merge it away.

A `contradicted-without-approval` row prints a decision note:

```
ℹ️ Decision note (for information, does not block)
What this PR changes: <behavior change in plain words, one or two sentences>
Earlier decision: <Person>, <date>, in <Kory Code / Linear / GitHub>: "<short quote>" (link)
Who chose this PR's version: <Person, date (link)> or "the coding agent (<model>), not a person"
```

An `extrapolates` or `extrapolated-without-approval` row prints a new-behavior note:

```
ℹ️ New behavior nobody asked for (does not block)
What this PR adds: <behavior in plain words>
Chosen by: <the coding agent (<model>) | Person, date (link)>
Closest thing a person asked for: <Person>, <date>, <source>: "<short quote>" (link)
```

The printer leaves out the closest-ask line when the row has none.

Rules:

1. One note per behavior change, not per line or per pasted clause. Rows with the same `behavior` sentence merge into one note. A merged note keeps the most specific chooser: a named person or model wins over a generic label. When one change departs from two earlier decisions, the note lists both. A new-behavior row whose behavior already has a decision note prints nothing more.
2. `behavior` describes what a person sees change. It is never pasted rule, skill, or code text. The printer never prints `pr_clause`. A row with no `behavior` prints `The review did not describe this change in plain words.`
3. Names, dates, and links to the source. The printer strips registry ids and verdict names. It drops a link that carries a registry id, and any link that is not a plain `http` or `https` URL free of spaces, brackets, parentheses, angle brackets, and backticks. It prints no approval wording.
4. A new-behavior row with `requested` true or `approval` `human` prints nothing. A `contradicted-without-approval` row always prints its note. A `changed-with-approval`, `implicitly-superseded`, `compatible`, or `insufficient-evidence` row prints nothing.
5. A note never asks anyone to approve, confirm, reply to the bot, or act in Kory Source.

There is no limit on the number of notes or the length of their text.

A code finding that rests on an approved item quotes that `decision_id`.

## Decisions section

Print the section from `posting.md` in the gate pass and the opinion pass. The notes appear only in Kory review output. The self-review pass runs the same check but does not print the section in its body. That body goes into the PR description and a PR comment, and a PR never carries a Decisions section or a human quote. The PR-body hook refuses one. The self-review pass shows the notes in chat for the author instead.

Write the mode's JSON and print it with the pack script. In the gate pass and the opinion pass, paste its stdout into the body. Do not reword it. The self-review pass shows that stdout in chat only.

```bash
node <review-pr>/scripts/decisions-summary.mjs <<'EOF'
{"mode":"review","repo":"owner/name","base":"<sha>","head":"<sha>","registry":"ok","decision_changes":false,"summary":"No decision changes","rows":[]}
EOF
```

The script prints the notes. It does not classify the rows again. Kory Source's automatic review prints with the same script.

When no note remains, the section body is `No decision changes.`

The JSON `summary` for that case is `No decision changes` with no period. The printed body uses the period.

## Unreachable

The check did not run when the investigate pack has no `## Review mode` section, when that mode errors or times out, when the answer is not this JSON, when `mode` is not `review`, when `registry` is not `ok`, when `head` is not the frozen head sha, or when `repo` cannot be read.

`registry` `unreachable` is that case. The summary is `Decisions were not checked.` Do not fill rows from memory.

The review still runs. Print the decisions line from `posting.md`. The self-review pass prints that line in chat, not in its body. Do not print the Decisions section. Do not claim that decisions were checked.

A reachable answer is a completed check. The section body is `No decision changes.` only when no note is printed.

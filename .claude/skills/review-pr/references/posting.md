# Review body

Print this shape once per pass. The head sha is the frozen `headSha` from the diff script. The role is `opinion` or `gate`.

```
**Kory Source (secondary reviewer)**

Reviewed head `<40-character sha>`
Role: gate
```

`Role: gate` marks the gate pass. `Role: opinion` marks the opinion pass. The model name is not the role.

When `references/decisions.md` says the registry was unreachable, the next line is:

```
Decisions were not checked.
```

Do not print a Decisions section on that pass.

When the registry answered, the next lines are the Decisions section. Print it before code findings. Findings stay empty. A note is not a review comment. It has no severity badge. It never blocks. It asks no one to act.

```
## Decisions

No decision changes.
```

That one line is the whole section when the printer prints no note.

When there are notes, replace that line with the printer's notes, one blank line between notes. Each note line ends with a two-space Markdown hard break, so each line renders on its own line.

```
## Decisions

ℹ️ Decision note (for information, does not block)
What this PR changes: Editors can no longer change apps that were made from a chat.
Earlier decision: Ada Example, November 24, 2026, in Linear: "engineers can edit every app" (https://linear.app/...)
Who chose this PR's version: the coding agent (Grok 4.7), not a person

ℹ️ New behavior nobody asked for (does not block)
What this PR adds: A failed save is reported once and the push goes ahead.
Chosen by: the coding agent (Grok 4.7)
Closest thing a person asked for: Ada Example, December 1, 2026, a coding session: "never stop a push for this" (https://...)
```

The rules for the notes are in `references/decisions.md`. A note never shows a registry id, a verdict name, approval wording, or pasted rule text. It never asks anyone to reply to the bot or act in Kory Source. Do not add a sentence that asks a person to approve, confirm, or act.

A pass with no findings adds one line after the Decisions section, or after the unreachable line: `No findings.`

Write each explanation as `references/rubric.md` requires. Choose the severity there.

Each code finding is one block after the Decisions section, or after the unreachable line. A decision row is not one of these badges. A code finding's first line is one of these badges. Then the path and line, the title, and the explanation.

- 🛑 Blocker — must fix before merge
- ⚠️ Warning
- 💡 Suggestion
- 💬 Nitpick

```
🛑 Blocker — must fix before merge
path/to/file.js:42
Title

What is wrong, and why it matters before merge.
```

The last lines are the model that served this session. Use the family and version the seat reported. Examples: `Grok 4.7`, `Sol 6.1`, `Opus 5.5`. Leave a raw id unchanged when it does not state a family and a version. Omit the footer when the session reports no model. Do not print a model that was requested and did not serve.

```
---
Model: Grok 4.7
```

More than one serving model uses `Models:` and joins the names with commas, in the order reported.

## Interactive PR comment

An interactive `/review-pr` posts one PR-level comment only after every pass is complete. Wrap the printed pass bodies in this header:

```
🤖 Review

Reviewed interactively. This is not a Kory Source gate review.

...each completed pass, in order...
```

In each pass body in that comment, replace `**Kory Source (secondary reviewer)**` with `**Interactive review**`. Keep the head, role, findings, and model lines unchanged. The wrapper identifies the comment as agent-authored and prevents an interactive review from claiming the Kory Source identity. Do not use this wrapper for an automatic runner or an author self-review.

## Author role

The self-review role prints this shape instead. Do not print `Kory Source (secondary reviewer)`. Do not print `Reviewed head`. Do not print `Role: gate` or `Role: opinion`.

```
🤖 **Author self-review**

Head `<40-character sha>`
Role: self-review

This comment is the author's own review-pr pass.
It is not a gate review.
It is not an independent review.

No findings.

---
Model: Grok 4.7
```

The first line starts with the `🤖` robot marker. The marker shows that an agent wrote the post. The record script refuses a section without it, and the comment hook refuses an unmarked post. The head sha is the frozen `headSha`. Keep the three sentences. Do not print a Decisions section, a decisions line, a registry id, or a human quote in this shape. This body goes into the PR description and a PR comment, and a PR never carries them. Show the decision notes in chat for the author instead. When there are findings, print them in place of `No findings.` Use the badges above. The author section always ends with the model footer, because that line ends the recorded section. When the session reports no model, print `Model: unknown`. Do not omit the footer. The caller posts this body. This file does not post it.

---
name: review-pr
description: Review the current branch, or one pull request. An interactive review posts one completed review to its open pull request.
---

# review-pr

Review one frozen snapshot. Print the result. An interactive `/review-pr` also posts one completed result to an open pull request.

The body shape is `references/posting.md`. The review steps are `references/rubric.md`. The decision check is `references/decisions.md`. Read each one before you use it.

## 1. Choose the snapshot

For local branch reviews and author passes, read the target's default branch with `gh repo view --json defaultBranchRef -q .defaultBranchRef.name`. For a base other than main, pass `--base <branch>` to the local diff command below and in `references/author-pass.md`.

- No argument reviews the current branch.
- A pull request number, a GitHub pull request URL, or either one followed by a quoted title reviews that pull request. The title is ignored.
- Any other argument is not this skill. Stop. Say that the command takes no argument, a number, a URL, or that reference with a quoted title.

Run the script from the repository root. `<review-pr>` is this skill's folder. In a Kory Code session it is the installed release's folder, as [Repository and skill paths](../ship-pr/references/repository.md) says. The scripts need `node`.

```bash
node <review-pr>/scripts/diff.mjs
node <review-pr>/scripts/diff.mjs --pr <number-or-url>
```

The script prints JSON. `headSha` is the frozen head. Review that diff. Do not read the branch again after the script returns. When `ok` is false, print `error` and stop. Do not post.

A prompt that already names one role, `opinion`, `gate`, or `self-review`, and already contains one frozen diff is one pass. Review that diff for that role. Print one body. Skip section 2. Still read approved decisions. Still follow the rubric. Do not post. The automatic runner owns its post. The self-review role prints the author shape in `references/posting.md`. It reviews every file the rubric keeps. It does not print the Kory Source header.

## 2. Choose the passes

Each pass is this same skill. The route is `review-pr`. `Role: gate` marks the gate. `Role: self-review` does not. The model does not.

A person's run with no named role does not include self-review. `finalize-pr` and `ship-pr` name that role before the push. The caller steps are `references/author-pass.md`.

A person's run with no named role:

1. Read prior Kory Source reviews of this head's pull request. A review counts when its body contains `Reviewed head` and a 40-character sha, and the author is `kory-source` or `kory-source[bot]`, or the body contains `Kory Source (secondary reviewer)`. A local branch with no pull request has no prior review.
2. No prior review of an ancestor of this head: this is the first head. Run two passes on the full diff. Opinion first. Gate second.
3. A prior review of an ancestor: this is a later head. The last reviewed head is the newest such sha that is an ancestor of `headSha`. Freeze the new changes:

```bash
node <review-pr>/scripts/diff.mjs --since <last-reviewed-sha>
node <review-pr>/scripts/diff.mjs --pr <number-or-url> --since <last-reviewed-sha>
```

Run the gate pass on that diff. Run the opinion pass on that same diff only when the model serving this session is a Grok seat. The model id contains `grok` when it is one. Any other model skips the opinion pass.

## 3. Read approved decisions

Do this before you look for defects. Follow `references/decisions.md` for this pass's frozen diff. That file calls the investigate skill's review mode. Do not compare decisions in this skill. Print that file's Decisions section in this pass's body. The gate pass includes it. The opinion pass includes it. The self-review pass does not print it in its body, because that body goes into the PR description. The self-review pass still runs the check and shows the notes in chat for the author.

## 4. Review

Follow `references/rubric.md` on the frozen diff. Print one body per pass, using `references/posting.md`.

For gate and self-review, also apply the extra review checks that the repository's instructions name, as `references/rubric.md` says.

The decision notes from `references/decisions.md` stay in the Decisions section. Each is a short plain-language note: a decision note or a new-behavior note. They are not review comments. They have no severity badge. Findings stay empty. The rubric does not drop them. They never block. The coding agent tells its user about them before it merges. The agent does not wait.

A `HUMAN ATTENTION:` finding never blocks either, whatever its badge. The coding agent applies the owner's recorded rules, fixes what it can, and lists the rest in its report. It never asks a person to reply to the bot.

The footer names the model that served this session. A different serving model is the review. Record that model. Do not reject it, discard it, or treat it as an error.

## 5. Print and post an interactive review

Only a person's `/review-pr` request with no named role uses this section. Complete every required pass first. Print each body. Then make one PR-level comment that contains the completed review.

For an explicit number or URL, check the frozen target with `gh pr view <number> --repo <owner>/<repo> --json state,headRefOid`. Post the completed review if the PR is open, including drafts. If the head moved, state that the newer commits were not reviewed. For a branch review with no argument, use `gh pr view --json number,url,state,headRefOid`. Post only if that open PR has the same head as the local snapshot. Otherwise print the review locally and explain why.

Before posting, read `references/posting.md` for the interactive wrapper. Write that wrapper and every completed pass to a temporary file. Use `gh pr comment <number> --repo <owner>/<repo> --body-file <file>` exactly once. Return the comment URL. If GitHub fails, report the error and do not claim the review was posted. Do not create a GitHub review. Do not use an inline comment.

The automatic runner posts its own Kory Source review. A prompt with a named role never posts here. `finalize-pr` and `ship-pr` invoke the `self-review` role and retain their separate author-review comment flow. Do not post that author review from this skill.

An unavailable account does not block the review. Use the model that served, and record it.

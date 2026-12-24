# Author pass

`finalize-pr` and `ship-pr` run this before every push of a ticket branch. A person's `/review-pr` with no named role is the opinion pass and the gate pass. It is not this pass.

## 1. Review the commit you will push

Run this from the repository root. `<review-pr>` is the review-pr skill's folder. In a Kory Code session it is the installed release's folder, as [Repository and skill paths](../../ship-pr/references/repository.md) says.

```bash
node <review-pr>/scripts/diff.mjs
```

`headSha` is the frozen head. It must be the commit you will push. If fixes are still uncommitted, commit them and run the script again.

Review that diff as role `self-review`. Print the author shape in `posting.md`. Do not print the Kory Source header. Do not post from `review-pr`.

Fix every blocker. Commit the fixes. Run the pass again on the new commit. A warning, a suggestion, or a nitpick does not block.

Run the checks this repository's own instructions name.

For a security, tenancy, or auth change, re-read that gate yourself after the pass.

## 2. Record the pass

The Head line is the current commit. The role line is `Role: self-review`. No blocker badge. Then:

```bash
<review-pr>/scripts/record-author-self-review <<'EOF'
...the printed body...
EOF
```

The script writes `author-self-review/<sha>.json` in the git directory, so it is never committed. It refuses a section with a Blocker or another commit's sha. A different commit needs its own record. In Kory Code, the installed script writes the record that the host's push hook reads.

## 3. Push, then publish the same text

Push only after the record exists.

On the first open, `gh pr create --draft --body-file <file>` includes this section in the description for this commit. Pass the path unquoted. Then post the same text once:

```bash
gh pr comment <n> --body-file <author-review.md>
```

The comment is the author's own review. It is not the Kory Source gate and it is not an independent review. Its first line is `🤖 **Author self-review**`, so it reads as agent-written.

After each later push, record the new commit first. Then post a new comment and replace the description section so its Head line is the new commit. A later automatic review is not held for that comment.

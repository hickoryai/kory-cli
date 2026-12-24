# Draft-first review loop

Kory Source reviews drafts. Open the PR as a draft, so the review findings are fixed
before people are asked to look and before CI runs again for each fix.

1. **Open a draft.** `gh pr create --draft …`. Kory Source starts by itself.
2. **Loop on the draft until the review is clean.** The bar is the
   [Kory gate](../../ship-pr/references/kory-source-gate.md) on this head. One push, one
   summary and one [re-review request](../../ship-pr/references/kory-source-gate.md#re-review)
   per batch of fixes. Never push to get a review. A failed required check is a finding too.
3. **Mark it ready:** `gh pr ready <n>`. For an authorized ship, an `outage-draft` verdict
   also allows this.
4. **Wait on the ready PR** with the [waiter](../../ship-pr/references/ci-wait.md). A green
   read before the run after ready has registered is not a pass.
5. **Required CI is red:** fix and push. Leave the PR ready.
6. **The fix is reviewed again.** Request the re-review of the new head and wait
   for it. A review from before the last push is stale.
7. **Done** when required CI is green and the gate holds, both on the head.

A PR that was already opened as ready keeps its normal loop. Do not turn it back into a
draft just to follow this order.

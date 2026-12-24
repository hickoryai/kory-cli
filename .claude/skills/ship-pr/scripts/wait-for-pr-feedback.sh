#!/usr/bin/env bash
# Exit when a PR has something the review loop must read, on the CURRENT head.
# Run it in the background with a tool that resumes the agent when the process
# exits (references/ci-wait.md). Do not wait for CI to turn green first: a Kory
# Blocker or an unacked Warning ends the wait while CI is still pending.
# Keep this bash 3.2 and BSD safe: macOS ships bash 3.2.
#
# A Kory gate or Blocker-free 5/5 review of the exact head meets the normal bar.
# In --ship mode a confirmed outage can waive a missing gate on the exact head,
# after a fresh CI and findings read. An outage is a service that is down, or
# reviews that have stalled on every PR of the repository. When the review is
# absent and no waiver applies, a budget exit after 30 minutes prints
# `waiting-for-kory`. Do not ship on unreadable reviews. KORY_SOURCE_MERGE_GATE=0|false|no|off does not change
# the bar, and any unknown value prints one warning.
#
# CI is what GitHub requires for this PR, so there is no repository setting. When
# no required check is reported, or all were skipped, GitHub's own merge state
# decides.
#
# Usage: wait-for-pr-feedback.sh [--ship] <pr> [budget-seconds|ack-timestamp] [ack-timestamp]
#   ack-timestamp  hide Warnings at or before this UTC instant (the previous
#                  verdict's `ack=`). Omit it after a new push. Resolution is
#                  one second.
# Once it starts to poll it exits 0 with one `FEEDBACK …` line in every case,
# including "nothing yet". A failed setup exits 1 with the reason on stderr.
set -uo pipefail

ship=0
if [ "${1:-}" = --ship ]; then
  ship=1
  shift
fi
PR="${1:?usage: wait-for-pr-feedback.sh [--ship] <pr> [budget-seconds|ack-timestamp] [ack-timestamp]}"
BUDGET="${FEEDBACK_BUDGET:-1800}"
SINCE="${FEEDBACK_SINCE:-}"
if [ "${2:-}" != "" ]; then
  case "$2" in
    *[!0-9]*) SINCE="$2" ;;
    *) BUDGET="$2" ;;
  esac
fi
if [ "${3:-}" != "" ]; then
  SINCE="$3"
fi
INTERVAL="${FEEDBACK_POLL_INTERVAL:-30}"
# Test bound only. Stops after N quiet polls with the same "nothing yet" verdict.
MAX_POLLS="${FEEDBACK_MAX_POLLS:-0}"
# Unreadable reads in a row before the wait says so, instead of reporting a
# possibly clean PR as pending until the budget ends.
PROBE_FAILURE_LIMIT=3

source "$(dirname "$0")/ship-target.sh" || exit 1
REPO="$(ship_target "$PR")" || exit 1
if [ "$ship" = 1 ]; then
  verify_ship_target "$PR" >/dev/null || exit 1
fi

# One scratch folder for the helpers and one for the responses. ship_support
# needs an empty folder, and an install outside this checkout leaves it empty.
support_tmp="$(mktemp -d)" || exit 1
trap 'rm -rf "$support_tmp"' EXIT
reads="$(mktemp -d)" || exit 1
trap 'rm -rf "$support_tmp" "$reads"' EXIT
support="$(ship_support "$support_tmp" "$REPO")" || exit 1
for helper in kory_head_review.py kory_source_ship_outage.py; do
  [ -r "$support/$helper" ] || { echo "Missing ship-pr helper: $helper" >&2; exit 1; }
done

if [ -n "$SINCE" ] && ! [[ "$SINCE" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(Z|\+00:00)$ ]]; then
  echo "FEEDBACK error bad-since pr=$PR — ack timestamp must be UTC YYYY-MM-DDTHH:MM:SSZ"
  exit 0
fi

# "<state> <headSha> <isDraft>", or nothing when unreadable.
pr_head() {
  gh pr view "$PR" --repo "$REPO" --json state,headRefOid,isDraft \
    -q '"\(.state) \(.headRefOid) \(.isDraft)"' 2>/dev/null || true
}

# The value of key= in a line of key=value tokens.
token() {
  local rest=" $2 "
  case "$rest" in
    *" $1="*)
      rest="${rest#*" $1="}"
      printf '%s' "${rest%% *}"
      ;;
  esac
}

# stdin: `gh pr checks --json bucket`. $1: its exit status.
# success, failure, pending, or skipped (nothing ran). Exit 1 is unreadable.
read -r -d '' CHECKS_PY <<'PY' || true
import json
import re
import sys

# gh can color JSON even on a pipe.
text = re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", sys.stdin.read())
buckets = {check["bucket"] for check in json.loads(text, strict=False)}
if buckets <= {"skipping"}:
    print("skipped")
elif buckets & {"fail", "cancel"}:
    print("failure")
elif "pending" in buckets:
    print("pending")
elif sys.argv[1] == "0" and buckets <= {"pass", "skipping"}:
    print("success")
else:
    sys.exit(1)
PY

# GitHub selects the required checks of this PR. Prints nothing when unreadable.
required_ci() {
  local out rc=0 state
  out="$(gh pr checks "$PR" --repo "$REPO" --required --json bucket 2>&1)" || rc=$?
  case "$out" in
    "no required checks reported on the "* | "no checks reported on the "*) state=skipped ;;
    *) state="$(printf '%s' "$out" | python3 -I -c "$CHECKS_PY" "$rc" 2>/dev/null)" || return 0 ;;
  esac
  if [ "$state" != skipped ]; then
    printf '%s' "$state"
    return 0
  fi
  # Nothing required ran. Ask for a positive merge state before that counts as
  # a pass. UNSTABLE alone reflects optional checks here.
  state="$(gh pr view "$PR" --repo "$REPO" --json mergeStateStatus -q .mergeStateStatus 2>/dev/null)" || return 0
  case "$state" in
    CLEAN | HAS_HOOKS | UNSTABLE) printf success ;;
    DRAFT | BLOCKED | BEHIND | DIRTY | UNKNOWN) printf pending ;;
  esac
}

# $1: a pr_head answer. A merged or closed PR has nothing left to wait for.
stop_if_ended() {
  case "$1" in
    MERGED\ *) echo "FEEDBACK merged pr=$PR"; exit 0 ;;
    CLOSED\ *) echo "FEEDBACK closed pr=$PR"; exit 0 ;;
  esac
}

sha_changed() {
  echo "FEEDBACK sha-changed old=${1:0:9} new=${2:0:9} — re-baseline, then wait again"
  exit 0
}

probe_broken() {
  echo "FEEDBACK error probe-broken sha=${full:0:9} — $1 unreadable ${2}x in a row; read it another way: $3"
  exit 0
}

gate_warning="$(python3 "$support/kory_head_review.py" --gate-warning 2>/dev/null || true)"
if [ -n "$gate_warning" ]; then
  echo "[wait-for-pr-feedback] $gate_warning" >&2
fi

deadline=$(($(date +%s) + BUDGET))
outage_head=""
outage_reason=""
full=""
head_misses=0
check_misses=0
commit_misses=0
pull_misses=0
review_misses=0
polls=0
while :; do
  polls=$((polls + 1))
  before="$(pr_head)"
  stop_if_ended "$before"
  now_full="$(printf '%s' "$before" | cut -d' ' -f2)"
  draft="${before##* }"

  head_ok=0 ci="" commit_rc=1 pull_rc=1 reviews_rc=1
  confirmed_outage=0
  if [ -n "$now_full" ]; then
    # `full` keeps the last readable head, so a push between polls shows here.
    [ -z "$full" ] || [ "$now_full" = "$full" ] || sha_changed "$full" "$now_full"
    full="$now_full"
    [ -z "$outage_head" ] || confirmed_outage=1
    ci="$(required_ci)"
    commit_rc=0 pull_rc=0 reviews_rc=0
    gh api "repos/$REPO/commits/$full" >"$reads/commit" 2>/dev/null || commit_rc=$?
    gh api --paginate "repos/$REPO/pulls/$PR/comments" >"$reads/pulls" 2>/dev/null || pull_rc=$?
    gh api --paginate "repos/$REPO/pulls/$PR/reviews" >"$reads/reviews" 2>/dev/null || reviews_rc=$?
    # A push during these reads would pin the new head's checks to the old sha.
    # Discard the poll. An empty re-read cannot prove the head is unchanged, so
    # it is a miss, not a push.
    after="$(pr_head)"
    stop_if_ended "$after"
    after_full="$(printf '%s' "$after" | cut -d' ' -f2)"
    if [ -n "$after_full" ]; then
      [ "$after_full" = "$full" ] || sha_changed "$full" "$after_full"
      head_ok=1
      # The checks of a draft say nothing about the ready PR, which can start its own.
      # The findings of this head still count.
      [ "${after##* }" = "$draft" ] || ci=pending
    fi
  fi
  outage_head=""

  # Kory posts a new review per head. `complete` waits until that review is
  # present. Unreadable stays open. A Blocker always wakes, a Warning once.
  kory_head=unreadable kory_blockers=0 kory_warnings=0 kory_wake=0 kory_wait=open kory_ack=""
  if [ "$head_ok" = 1 ] && [ "$commit_rc" = 0 ]; then
    kory_args=("$full" "$reads/reviews" "$reads/pulls" "$reads/commit")
    [ -z "$SINCE" ] || kory_args+=("$SINCE")
    [ "$confirmed_outage" = 0 ] || kory_args=(--outage "${kory_args[@]}")
    # `gh api --paginate` can print earlier pages and then fail. A finding on
    # those pages still counts. The read itself is not complete.
    [ "$pull_rc" = 0 ] && [ "$reviews_rc" = 0 ] || kory_args=(--incomplete "${kory_args[@]}")
    kory_line="$(python3 "$support/kory_head_review.py" "${kory_args[@]}" 2>/dev/null || true)"
    if [ -n "$(token kory_head "$kory_line")" ]; then
      kory_head="$(token kory_head "$kory_line")"
      kory_blockers="$(token kory_blockers "$kory_line")"
      kory_warnings="$(token kory_warnings "$kory_line")"
      kory_wake="$(token kory_wake "$kory_line")"
      kory_wait="$(token kory_wait "$kory_line")"
      kory_ack="$(token kory_ack "$kory_line")"
    fi
  fi

  # One miss is a failed request. Each count clears only when that read works.
  if [ "$head_ok" = 1 ]; then
    head_misses=0
    if [ -n "$ci" ]; then check_misses=0; else check_misses=$((check_misses + 1)); fi
    if [ "$commit_rc" = 0 ]; then commit_misses=0; else commit_misses=$((commit_misses + 1)); fi
    if [ "$pull_rc" = 0 ]; then pull_misses=0; else pull_misses=$((pull_misses + 1)); fi
    if [ "$reviews_rc" != 0 ] ||
      { [ "$commit_rc" = 0 ] && [ "$pull_rc" = 0 ] && [ "$kory_head" = unreadable ]; }; then
      review_misses=$((review_misses + 1))
    else
      review_misses=0
    fi
  else
    head_misses=$((head_misses + 1))
    ci=""
  fi

  short="${full:0:9}"
  echo "[wait-for-pr-feedback] $(date -u +%H:%M:%SZ) poll=$polls pr=$PR sha=${short:-unknown} ci=${ci:-unreadable} kory=$kory_head" >&2
  state="sha=$short ci=${ci:-unreadable} kory_head=$kory_head kory_blockers=$kory_blockers kory_warnings=$kory_warnings"
  # The newest Blocker or Warning time. Without it, the restart this verdict
  # asks for would wake on the same Warning again.
  [ -z "$kory_ack" ] || state="$state ack=$kory_ack"

  if [ "$ci" = failure ]; then
    also=""
    [ "$kory_wake" != 1 ] || also=" also=kory"
    echo "FEEDBACK ci-failure $state$also"
    exit 0
  fi
  if [ "$kory_wake" = 1 ]; then
    echo "FEEDBACK kory $state"
    exit 0
  fi
  [ "$head_misses" -lt "$PROBE_FAILURE_LIMIT" ] ||
    probe_broken "the PR head" "$head_misses" "gh pr view $PR --repo $REPO --json state,headRefOid"
  [ "$commit_misses" -lt "$PROBE_FAILURE_LIMIT" ] ||
    probe_broken "the head commit" "$commit_misses" "gh api repos/$REPO/commits/$full"
  [ "$review_misses" -lt "$PROBE_FAILURE_LIMIT" ] ||
    probe_broken "Kory reviews" "$review_misses" "gh api --paginate repos/$REPO/pulls/$PR/reviews"
  [ "$pull_misses" -lt "$PROBE_FAILURE_LIMIT" ] ||
    probe_broken "pull comments" "$pull_misses" "gh api --paginate repos/$REPO/pulls/$PR/comments"
  [ "$check_misses" -lt "$PROBE_FAILURE_LIMIT" ] ||
    probe_broken "required checks" "$check_misses" "gh pr checks $PR --repo $REPO --required --json name,bucket,state"

  # A clean gate review, or a 5/5 review, of this exact head.
  if [ "$ci" = success ] && [ "$kory_head" = present ] && [ "$kory_wait" = done ] && [ "$kory_blockers" = 0 ]; then
    echo "FEEDBACK complete $state head=$full bar=kory"
    exit 0
  fi
  # An incomplete read is `unreadable`, so `absent` means every list was read.
  # The draft state has to be the same before and after the reads.
  if [ "$ship" = 1 ] && [ "$ci" = success ] && [ "$kory_head" = absent ] && [ "$after" = "OPEN $full $draft" ] &&
    python3 "$support/kory_source_ship_outage.py" authorize "$REPO" "$PR" "$full"; then
    if [ "$confirmed_outage" = 0 ]; then
      outage_reason=""
      if python3 "$support/kory_source_ship_outage.py" probe; then
        outage_reason="Kory Source was down"
      elif [ "$kory_wait" = done ] && python3 "$support/kory_source_ship_outage.py" stalled "$REPO"; then
        outage_reason="Kory Source reviews had stalled"
      fi
      if [ -n "$outage_reason" ]; then
        # The probes take time. Read CI, head and findings again before using
        # this result, including Blockers from any role on this head.
        outage_head="$full"
        continue
      fi
    elif [ "$draft" = true ]; then
      echo "FEEDBACK outage-draft sha=$short head=$full"
      exit 0
    else
      skipped_at="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
      if gh pr comment "$PR" --repo "$REPO" \
        --body "🤖 Bot note: Kory Source review for $full was skipped because $outage_reason at $skipped_at." \
        >/dev/null; then
        echo "FEEDBACK complete sha=$short ci=$ci kory_head=waived kory_blockers=0 kory_warnings=0 head=$full bar=outage-waiver"
      else
        echo "FEEDBACK error outage-comment-failed head=$full — retry the waiter before merging"
      fi
      exit 0
    fi
  fi

  remaining=$((deadline - $(date +%s)))
  if [ "$remaining" -le 0 ] || { [ "$MAX_POLLS" -gt 0 ] && [ "$polls" -ge "$MAX_POLLS" ]; }; then
    # The 30 minutes have passed and the gate review is still absent.
    if [ "$kory_head" = absent ] && [ "$kory_wait" = done ]; then
      note="Kory has not reviewed this head. The ship keeps waiting and does not merge. Request the review with request_review or a PR comment that says only \`@kory-source re-review\`; never push to get one."
      if [ "$ci" = success ]; then
        echo "FEEDBACK waiting-for-kory $state — $note Call again to keep waiting."
      else
        echo "FEEDBACK none $state — budget exhausted, call again to keep waiting. $note"
      fi
    else
      echo "FEEDBACK none $state — budget exhausted, call again to keep waiting."
    fi
    exit 0
  fi
  # Never sleep past the deadline.
  if [ "$remaining" -lt "$INTERVAL" ]; then sleep "$remaining"; else sleep "$INTERVAL"; fi
done

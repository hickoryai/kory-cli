#!/usr/bin/env bash
# The repository, helper and merge checks of ship-pr. wait-for-pr-feedback.sh
# sources it. Run directly, it is the read-only preflight before a merge:
#   ship-target.sh <pr-number> <reviewed-full-sha>
# Keep this bash 3.2 and BSD safe: macOS ships bash 3.2 and BSD realpath.

# Lowercase portably. Bash 3.2 has no case-changing parameter expansion.
ship_lower() {
  printf '%s' "$1" | LC_ALL=C tr '[:upper:]' '[:lower:]'
}

# Print the physical path of an existing directory. BSD realpath has no -e.
# Clear CDPATH so a relative path never resolves elsewhere or prints twice.
ship_dir() {
  [[ -d "$1" ]] && (CDPATH='' cd -P -- "$1" && pwd -P)
}

# Print owner/repo of origin. Never let gh's ambient repository override it.
ship_target() {
  local remote repo
  [[ "$1" =~ ^[1-9][0-9]*$ ]] || { echo "Expected a PR number" >&2; return 1; }
  remote="$(git remote get-url origin)" || return 1
  case "$remote" in
    https://github.com/*|ssh://git@github.com/*) repo="${remote#*github.com/}" ;;
    git@github.com:*) repo="${remote#*:}" ;;
    *) echo "Expected a github.com origin" >&2; return 1 ;;
  esac
  repo="${repo%/}"
  repo="${repo%.git}"
  if [[ ! "$repo" =~ ^[a-zA-Z0-9-]+/[a-zA-Z0-9_.-]+$ || "${GH_HOST:-github.com}" != github.com ||
        ( -n "${GH_REPO:-}" && "$(ship_lower "$GH_REPO")" != "$(ship_lower "$repo")" ) ]]; then
    echo "GitHub repository does not match origin" >&2
    return 1
  fi
  printf '%s\n' "$(ship_lower "$repo")"
}

# Without a Kory Code install, export the helpers from the commit where this
# branch left the default branch. The branch's own edits never run, nothing is
# fetched, and a rebase picks up gate fixes. $2 is a caller-owned empty dir and
# $3 the GitHub repository. Local refs can be moved, so GitHub must confirm the
# default branch name and that the branch contains the merge base. Replace refs
# stay off.
ship_support_from_merge_base() {
  local checkout="$1" scratch="$2" repo="$3" default branch github_default base status path name
  local folder=.claude/skills/ship-pr/support
  local helpers="$folder/kory_head_review.py $folder/kory_source_review.py $folder/kory_source_ship_outage.py"
  scratch="$(ship_dir "$scratch")" ||
    { echo "ship-pr support needs an empty scratch directory" >&2; return 1; }
  [[ "$scratch/" != "$checkout/"* ]] ||
    { echo "The ship-pr scratch directory must be outside the checkout" >&2; return 1; }
  [[ "$repo" =~ ^[a-z0-9-]+/[a-z0-9_.-]+$ ]] ||
    { echo "ship-pr support needs the GitHub repository" >&2; return 1; }
  default="$(git symbolic-ref --quiet refs/remotes/origin/HEAD)" ||
    { echo "No origin default branch. Run: git remote set-head origin --auto" >&2; return 1; }
  branch="${default#refs/remotes/origin/}"
  github_default="$(gh api "repos/$repo" --jq .default_branch 2>/dev/null)" || github_default=
  [[ "$github_default" =~ ^[A-Za-z0-9._/-]+$ && "$branch" == "$github_default" ]] ||
    { echo "Local origin HEAD ${branch:-unset} is not GitHub default branch ${github_default:-unreadable} for $repo" >&2; return 1; }
  base="$(git -c core.useReplaceRefs=false merge-base HEAD "$default")" ||
    { echo "No merge base between HEAD and origin/$branch. Fetch origin first." >&2; return 1; }
  status="$(gh api "repos/$repo/compare/$base...$branch" --jq .status 2>/dev/null)" || status=unreadable
  case "$status" in
    ahead|identical) ;;
    *) echo "GitHub $repo $branch does not contain merge base $base (compare: ${status:-empty})" >&2; return 1 ;;
  esac
  # From the top folder: the caller may stand in a subfolder.
  # shellcheck disable=SC2086 # helpers is a fixed list of paths without spaces
  if ! (cd "$checkout" && git -c core.useReplaceRefs=false archive -o "$scratch/support.tar" "$base" -- $helpers 2>/dev/null) ||
     ! tar -xf "$scratch/support.tar" --strip-components=4 -C "$scratch"; then
    find "$scratch" -mindepth 1 -delete
    echo "Cannot export ship-pr support from merge base $base. The default branch must hold the installed ship-pr skill, and this branch must include that commit." >&2
    return 1
  fi
  rm -f "$scratch/support.tar"
  for path in $helpers; do
    name="$scratch/${path##*/}"
    if [[ ! -f "$name" || -L "$name" ||
          "$(git hash-object --no-filters "$name")" != "$(git -c core.useReplaceRefs=false rev-parse "$base:$path")" ]]; then
      find "$scratch" -mindepth 1 -delete
      echo "ship-pr helper ${path##*/} does not match merge base $base" >&2
      return 1
    fi
  done
  echo "ship-pr support: no Kory Code install; helpers from $repo $branch merge base ${base:0:12}" >&2
  printf '%s\n' "$scratch"
}

# Print the folder of the Python gate helpers. It is never inside the checkout
# under review, so a PR cannot change the code that judges it.
ship_support() {
  local root support checkout
  checkout="$(git rev-parse --show-toplevel)" || return 1
  checkout="$(ship_dir "$checkout")" || return 1
  # Kory Code sets both variables in every session. Neither one means a laptop
  # or another plain checkout. A session with a broken install fails here and
  # never falls back.
  if [[ -z "${KORY_CODE_ROOT:-}" && -z "${KORY_CODE_SESSION_ID:-}" ]]; then
    ship_support_from_merge_base "$checkout" "${1:-}" "${2:-}"
    return
  fi
  root="$(ship_dir "${KORY_CODE_ROOT:-}")" ||
    { echo "Missing Kory Code install at ${KORY_CODE_ROOT:-an unset KORY_CODE_ROOT}" >&2; return 1; }
  # Resolve from the host, never from the invoking script's work tree.
  support="$(ship_dir "$root/relay/current/skills/ship-pr/support")" &&
    [[ "$support/" == "$root/"* && "$support/" != "$checkout/"* ]] ||
    { echo "Missing installed ship-pr support outside the checkout" >&2; return 1; }
  printf '%s\n' "$support"
}

# Checks that the pull request is this branch at the reviewed head, and prints
# the repository's merge method. Stock macOS may have no jq, so this is Python.
read -r -d '' SHIP_VERIFY_PY <<'PY' || true
import json
import sys

repo, number, branch, head, reviewed = sys.argv[1:6]
project, pull = (json.loads(text) for text in sys.argv[6:8])
base, source = pull["base"], pull["head"]
assert base["repo"]["full_name"].lower() == source["repo"]["full_name"].lower() == repo
assert str(pull["number"]) == number and pull["state"] == "open"
assert base["ref"] and base["ref"] == project["default_branch"]
assert source["ref"] == branch and source["sha"] == head == reviewed
for method in ("squash", "merge", "rebase"):
    if project.get("allow_merge_commit" if method == "merge" else "allow_%s_merge" % method) is True:
        print("--" + method)
        break
else:
    sys.exit(1)
PY

# Read-only preflight. The caller must still check authorization, CI, reviews
# and use --match-head-commit. Never execute the returned text as a command.
verify_ship_target() {
  local repo pr metadata pull head branch
  pr="$1"
  repo="$(ship_target "$pr")" || return 1
  head="$(git rev-parse --verify HEAD)" || return 1
  branch="$(git symbolic-ref --short HEAD)" || return 1
  # Only the fields the check reads: a pull request body can exceed the
  # size limit of one argument.
  metadata="$(gh api "repos/$repo" --jq '{default_branch, allow_squash_merge, allow_merge_commit, allow_rebase_merge}')" || return 1
  pull="$(gh api "repos/$repo/pulls/$pr" --jq '{number, state,
    base: {ref: .base.ref, repo: {full_name: .base.repo.full_name}},
    head: {ref: .head.ref, sha: .head.sha, repo: {full_name: .head.repo.full_name}}}')" || return 1
  python3 -I -c "$SHIP_VERIFY_PY" "$repo" "$pr" "$branch" "$head" "${2:-$head}" "$metadata" "$pull" 2>/dev/null ||
    { echo "Cannot verify PR repository, base, branch, head or merge method" >&2; return 1; }
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  repo="$(ship_target "${1:?PR number required}")" || exit 1
  support_tmp="$(mktemp -d)" || exit 1
  trap 'rm -rf "$support_tmp"' EXIT
  support="$(ship_support "$support_tmp" "$repo")" || exit 1
  if [[ -n "${KORY_CODE_SESSION_ID:-}" ]]; then
    python3 "$support/kory_source_ship_outage.py" authorize "$repo" "$1" "${2:?reviewed head required}" ||
      { echo "Missing active ship authorization for this head" >&2; exit 1; }
  fi
  verify_ship_target "${1:?PR number required}" "${2:?reviewed head required}"
fi

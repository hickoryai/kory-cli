#!/bin/sh
# Point this clone (and its worktrees) at the repository's hooks in .githooks.
set -eu

cd "$(dirname "$0")/.."

current=$(git config --get core.hooksPath || true)
if [ -n "$current" ] && [ "$current" != ".githooks" ]; then
  echo "core.hooksPath is already '$current'; not replacing it." >&2
  echo "Run .githooks/pre-commit from that directory's pre-commit hook instead." >&2
  exit 1
fi

hooks_dir=$(git rev-parse --git-common-dir)/hooks
if [ -z "$current" ]; then
  for hook in "$hooks_dir"/*; do
    case "$hook" in *.sample) continue ;; esac
    if [ -f "$hook" ] && [ -x "$hook" ]; then
      echo "$hook is active and would stop running; move it before installing." >&2
      exit 1
    fi
  done
fi

git config --local core.hooksPath .githooks
echo "Installed git hooks from .githooks"

#!/usr/bin/env python3
"""PreToolUse hook: run the shared review-pr author self-review gate.

The gate lives in the review-pr skill pack, not in this repository. This
shim finds the pack the way the pack documents it (a checkout copy at
``.claude/skills/review-pr``, else ``~/.claude/skills/review-pr``) and runs
its ``hooks/entry.py`` with the same hook payload.

On a ticket branch the pack refuses ``git push`` without a passing author
record for the pushed commit, and ``gh pr create`` whose description does
not carry that recorded section. Other branches are not gated.

When the pack is missing or crashes, a ``git push`` or ``gh pr create`` on
a ticket branch is refused and the message names the install path. Every
other command is allowed.
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
PACK_LINK = "~/.claude/skills/review-pr"
TICKET_BRANCH_RE = re.compile(r"(?<![A-Za-z])HAI-\d+-", re.IGNORECASE)
TIMEOUT_SECONDS = 25


def pack_entry() -> Path | None:
    for root in (REPO_ROOT / ".claude/skills/review-pr", Path(PACK_LINK).expanduser()):
        entry = root / "hooks" / "entry.py"
        if entry.is_file():
            return entry
    return None


def _gated_verb(command: str) -> str | None:
    lowered = command.lower()
    if "git" in lowered and "push" in lowered:
        return "git push"
    if "gh" in lowered and "pr" in lowered and "create" in lowered:
        return "gh pr create"
    return None


def _branch(cwd: str) -> str | None:
    try:
        result = subprocess.run(
            ["git", "-C", cwd, "rev-parse", "--abbrev-ref", "HEAD"],
            capture_output=True,
            text=True,
            timeout=5,
            check=False,
        )
    except (subprocess.SubprocessError, OSError):
        return None
    if result.returncode != 0:
        return None
    return result.stdout.strip() or None


def fail_closed(payload: object, problem: str) -> int:
    """Refuse a ticket-branch push or PR create when the pack cannot run."""
    if not isinstance(payload, dict):
        return 0
    params = payload.get("tool_input") or payload.get("toolInput") or payload.get("params") or {}
    command = params.get("command") if isinstance(params, dict) else None
    if not isinstance(command, str):
        return 0
    verb = _gated_verb(command)
    if verb is None:
        return 0
    cwd = payload.get("cwd")
    branch = _branch(cwd if isinstance(cwd, str) and cwd else os.getcwd()) or ""
    if not (TICKET_BRANCH_RE.search(command) or TICKET_BRANCH_RE.search(branch)):
        return 0
    message = (
        f"BLOCKED by review-pr: refusing `{verb}` on a ticket branch. {problem} "
        f"Install the review-pr skill pack at {PACK_LINK} "
        "(Kory Code code-install publishes it to relay/current/skills/review-pr and links that path)."
    )
    print(message, file=sys.stderr)
    print(json.dumps({"decision": "deny", "reason": message}))
    return 2


def main() -> int:
    raw = sys.stdin.read()
    try:
        payload = json.loads(raw)
    except ValueError:
        return 0
    entry = pack_entry()
    if entry is None:
        return fail_closed(payload, "The review-pr pack is not installed.")
    try:
        result = subprocess.run(
            [sys.executable, str(entry)],
            input=raw,
            capture_output=True,
            text=True,
            timeout=TIMEOUT_SECONDS,
            check=False,
        )
    except (subprocess.SubprocessError, OSError) as exc:
        return fail_closed(payload, f"The review-pr pack at {entry} did not run ({exc}).")
    if result.returncode not in (0, 2):
        detail = result.stderr.strip().splitlines()[-1:] or [f"exit {result.returncode}"]
        return fail_closed(payload, f"The review-pr pack at {entry} failed: {detail[0]}")
    sys.stdout.write(result.stdout)
    sys.stderr.write(result.stderr)
    return result.returncode


if __name__ == "__main__":
    sys.exit(main())

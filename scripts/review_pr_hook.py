#!/usr/bin/env python3
"""PreToolUse hook: run the shared review-pr author self-review gate.

The gate lives in the review-pr skill pack, not in this repository. This
shim runs the first pack it finds, in ``pack_roots()`` order, through its
``hooks/entry.py`` with the same hook payload. The agent-neutral install is
``~/.agents/skills/review-pr``; the ``.claude`` paths are a legacy fallback
until every install publishes there.

On a ticket branch the pack refuses ``git push`` without a passing author
record for the pushed commit, and ``gh pr create`` whose description does
not carry that recorded section. Other branches are not gated.

When the pack is missing or crashes, a ``git push`` or ``gh pr create`` on
a ticket branch, or on a branch that cannot be read, is refused and the
message names the install path. Every other command is allowed.
"""

from __future__ import annotations

import json
import os
import re
import shlex
import subprocess
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
INSTALL_PATH = "~/.agents/skills/review-pr"
TICKET_BRANCH_RE = re.compile(r"(?<![A-Za-z])HAI-\d+-", re.IGNORECASE)
TIMEOUT_SECONDS = 25


def pack_roots() -> list[Path]:
    roots = [REPO_ROOT / ".agents/skills/review-pr"]
    skills_dir = os.environ.get("KORY_SKILLS_DIR")
    if skills_dir:
        roots.append(Path(skills_dir).expanduser() / "review-pr")
    roots += [
        Path(INSTALL_PATH).expanduser(),
        REPO_ROOT / ".claude/skills/review-pr",
        Path("~/.claude/skills/review-pr").expanduser(),
    ]
    return roots


def pack_entry() -> Path | None:
    for root in pack_roots():
        entry = root / "hooks" / "entry.py"
        if entry.is_file():
            return entry
    return None


_SEPARATOR_RE = re.compile(r"(&&|\|\||[;&|()])")
_SEPARATORS = frozenset({"&&", "||", ";", "&", "|", "(", ")"})
_WRAPPERS = frozenset({"sudo", "command", "env", "nohup", "builtin", "exec", "time"})
_SHELLS = frozenset({"bash", "sh", "zsh", "dash"})
_GIT_VALUE_OPTS = frozenset({"-C", "-c", "--git-dir", "--work-tree", "--namespace", "--config-env", "--exec-path"})
_ASSIGNMENT_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*=.*")
# An unparseable command falls back to this word match so the gate stays closed.
_LOOSE_GIT_PUSH_RE = re.compile(r"\bgit\b.*\bpush\b", re.DOTALL)
_LOOSE_PR_CREATE_RE = re.compile(r"\bgh\b\s+pr\s+create\b")


def _simple_commands(command: str) -> list[list[str]] | None:
    try:
        words = shlex.split(_SEPARATOR_RE.sub(r" \1 ", command.replace("\n", " ; ")), posix=True)
    except ValueError:
        return None
    commands: list[list[str]] = [[]]
    for word in words:
        if word in _SEPARATORS:
            commands.append([])
        else:
            commands[-1].append(word)
    return [words for words in commands if words]


def _verb_of(words: list[str]) -> str | None:
    index = 0
    while index < len(words) and (_ASSIGNMENT_RE.fullmatch(words[index]) or words[index] in _WRAPPERS):
        index += 1
    if index >= len(words):
        return None
    program = words[index].rsplit("/", 1)[-1]
    rest = words[index + 1 :]
    if program == "eval":
        return _gated_verb(" ".join(rest))
    if program in _SHELLS and "-c" in rest[:-1]:
        return _gated_verb(rest[rest.index("-c") + 1])
    if program == "git":
        position = 0
        while position < len(rest) and rest[position].startswith("-"):
            takes_value = rest[position] in _GIT_VALUE_OPTS
            position += 2 if takes_value else 1
        if position < len(rest) and rest[position] == "push":
            return "git push"
    if program == "gh" and rest[:2] == ["pr", "create"]:
        return "gh pr create"
    return None


def _gated_verb(command: str) -> str | None:
    commands = _simple_commands(command)
    if commands is None:
        if _LOOSE_GIT_PUSH_RE.search(command):
            return "git push"
        if _LOOSE_PR_CREATE_RE.search(command):
            return "gh pr create"
        return None
    for words in commands:
        verb = _verb_of(words)
        if verb is not None:
            return verb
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
    branch = _branch(cwd if isinstance(cwd, str) and cwd else os.getcwd())
    if branch is not None and not (TICKET_BRANCH_RE.search(command) or TICKET_BRANCH_RE.search(branch)):
        return 0
    message = (
        f"BLOCKED by review-pr: refusing `{verb}` on a ticket branch or an unreadable branch. {problem} "
        f"Install the review-pr skill pack at {INSTALL_PATH} (Kory Code code-install publishes it there)."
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

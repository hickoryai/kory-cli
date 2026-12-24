"""One reading of the hook payloads of Claude Code, Codex, Grok, agy and the kory CLI.

Clients name the same things differently. Tools are recognised by the shape of
their input, not by a list of names, so a renamed tool is still read.
"""

from __future__ import annotations

import json
import re
import shlex
from pathlib import Path
from typing import NamedTuple

_PATHS = ("resolvedPath", "file_path", "filePath", "path", "target_file", "Path", "TargetFile")
_CONTENTS = ("content", "contents", "file_text", "Content", "CodeContent")
_OLD = ("old_string", "oldString", "old_str", "before", "Target", "TargetContent")
_NEW = ("new_string", "newString", "new_str", "after", "Replacement", "ReplacementContent")
_PATCH_FILE = re.compile(r"^\*\*\* (Add|Update|Delete) File: (.+?)\s*$")
_PATCH_MOVE = re.compile(r"^\*\*\* Move to: (.+?)\s*$")
# Codex also matches a line that differs only in blank space at its ends or in typography.
_PLAIN = str.maketrans(
    dict.fromkeys("\u2010\u2011\u2012\u2013\u2014\u2015\u2212", "-")
    | dict.fromkeys("\u2018\u2019\u201a\u201b", "'")
    | dict.fromkeys("\u201c\u201d\u201e\u201f", '"')
    | dict.fromkeys(
        "\u00a0\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u202f\u205f\u3000", " "
    )
)
_SAME = (str, str.rstrip, str.strip, lambda line: line.strip().translate(_PLAIN))


def _first(data: dict, names: tuple[str, ...]) -> object:
    return next((data[name] for name in names if data.get(name) is not None), None)


def _text(data: dict, names: tuple[str, ...]) -> str | None:
    value = _first(data, names)
    return value if isinstance(value, str) else None


class Hunk(NamedTuple):
    """One part of a patch: the lines ``old`` below the line ``anchor`` become ``new``."""

    anchor: str
    old: list[str]
    new: list[str]
    at_end: bool


def _find(lines: list[str], part: list[str], start: int, at_end: bool = False) -> int | None:
    """Where ``part`` is in ``lines`` from ``start`` on, as Codex looks for it."""
    last = len(lines) - len(part)
    places = range(last if at_end and last >= 0 else start, last + 1)
    for same in _SAME:
        wanted = [same(line) for line in part]
        for at in places:
            if [same(line) for line in lines[at : at + len(part)]] == wanted:
                return at
    return None


def _apply_hunks(text: str, hunks: list[Hunk]) -> str | None:
    """The file after a patch, or None when Codex would refuse the patch."""
    lines = text.split("\n")
    if not lines[-1]:
        lines.pop()
    changes, start = [], 0
    for anchor, old, new, at_end in hunks:
        if anchor:
            at = _find(lines, [anchor], start)
            if at is None:
                return None
            start = at + 1
        if not old:
            # Codex adds lines with no context at the end of the file, whatever the anchor.
            end = len(lines) - 1 if lines and not lines[-1] else len(lines)
            changes.append((end, 0, new))
            continue
        at = _find(lines, old, start, at_end)
        if at is None and not old[-1]:
            old, new = old[:-1], new[:-1] if new and not new[-1] else new
            at = _find(lines, old, start, at_end)
        if at is None:
            return None
        changes.append((at, len(old), new))
        start = at + len(old)
    # Codex sorts by position and applies from the back, so at one position the last goes first.
    changes.sort(key=lambda change: change[0])
    for at, size, new in reversed(changes):
        lines[at : at + size] = new
    if not lines or lines[-1]:
        lines.append("")
    return "\n".join(lines)


class Edit:
    """One file an edit tool changes. ``content`` replaces it.

    ``replacements`` or the ``hunks`` of a patch change parts of it. A patch that moves a
    file changes the text of ``source`` and writes the whole result to ``path``.
    """

    def __init__(self, path: str, content: str | None = None, replacements: list | None = None):
        self.path = path
        self.content = content
        self.replacements: list[tuple[str, str, bool]] = replacements or []
        self.hunks: list[Hunk] = []
        self.source: str | None = None

    @property
    def removes(self) -> bool:
        return self.content is None and not self.replacements and not self.hunks

    @property
    def replaced(self) -> str:
        """The text this edit takes out."""
        parts = [old for old, _, _ in self.replacements]
        return "\n".join(parts + [line for hunk in self.hunks for line in hunk.old])

    def apply(self, text: str) -> str | None:
        """The file after this edit, or None when it cannot be worked out."""
        if self.content is not None:
            return self.content
        if self.hunks:
            return _apply_hunks(text, self.hunks)
        for old, new, everywhere in self.replacements:
            if not old or old not in text:
                return None
            text = text.replace(old, new, -1 if everywhere else 1)
        return text


class Payload:
    def __init__(self, data: dict):
        self.data = data
        # agy sends hookEventName as Grok does, so its own fields are looked for first.
        if "conversationId" in data:
            self.client = "agy"
        elif "event" in data and not {"hook_event_name", "hookEventName"} & set(data):
            self.client = "kory"
        elif "hookEventName" in data:
            self.client = "grok"
        else:
            self.client = "claude"  # Codex uses the same payload and answers.
        call = data.get("toolCall") if isinstance(data.get("toolCall"), dict) else {}
        name = _first(data, ("tool_name", "toolName")) or call.get("name")
        self.tool = name if isinstance(name, str) else ""
        given = _first(data, ("tool_input", "toolInput"))
        given = call.get("args") if given is None else given
        self.input: dict = dict(given) if isinstance(given, dict) else {}
        if isinstance(given, str):
            self.input = {"command": given}
        if isinstance(data.get("resolvedPath"), str):
            self.input["resolvedPath"] = data["resolvedPath"]
        session = _text(data, ("session_id", "sessionId", "conversationId"))
        self.session = session.strip() if session else ""
        spaces = data.get("workspacePaths")
        cwd = _text(data, ("cwd", "working_dir")) or (spaces[0] if spaces else None)
        self.cwd = cwd if isinstance(cwd, str) and cwd else None

    @property
    def command(self) -> str | None:
        value = _first(self.input, ("command", "cmd", "CommandLine"))
        if isinstance(value, list):
            return shlex.join(str(part) for part in value)
        return value if isinstance(value, str) else None

    @property
    def command_cwd(self) -> str | None:
        value = _text(self.input, ("workdir", "cwd", "Cwd"))
        if value and self.cwd:
            return str(Path(self.cwd) / Path(value).expanduser())
        return value or self.cwd

    @property
    def edits(self) -> list[Edit]:
        # A tool of another server may write to a path that is not on this machine.
        if self.tool.startswith(("mcp__", "mcp_")):
            return []
        patch = _text(self.input, ("command", "patch", "input")) or ""
        if "*** Begin Patch" in patch:
            return _patched(patch)
        path = _text(self.input, _PATHS)
        if not path:
            return []
        content = _text(self.input, _CONTENTS)
        if content is not None:
            return [Edit(path, content=content)]
        steps = _first(self.input, ("edits", "ReplacementChunks"))
        found = []
        for step in steps if isinstance(steps, list) else [self.input]:
            old = _text(step, _OLD) if isinstance(step, dict) else None
            if old is not None:
                everywhere = _first(step, ("replace_all", "replaceAll", "AllowMultiple"))
                found.append((old, _text(step, _NEW) or "", bool(everywhere)))
        if found:
            return [Edit(path, replacements=found)]
        return [Edit(path)] if re.search(r"delete|remove", self.tool, re.I) else []

    @property
    def turn_flag(self) -> bool | None:
        """Whether a hook already kept this turn going, or None when the client does not say."""
        value = _first(self.data, ("stop_hook_active", "stopHookActive", "continuationActive"))
        return value if isinstance(value, bool) else None

    @property
    def finished(self) -> bool:
        """Whether this ``Stop`` is a normal end, not a cancel, an error or a closing session."""
        if self.client == "agy":
            return self.data.get("terminationReason", "NO_TOOL_CALL") == "NO_TOOL_CALL"
        return self.client != "grok" or self.data.get("reason", "end_turn") == "end_turn"

    @property
    def reply(self) -> str:
        value = _text(self.data, ("last_assistant_message", "lastAssistantMessage"))
        if value is None and isinstance(self.data.get("transcriptPath"), str):
            return _agy_reply(Path(self.data["transcriptPath"]))
        return value or ""

    @property
    def result(self) -> object:
        return _first(self.data, ("tool_response", "toolResult", "tool_output", "result"))


def _agy_reply(path: Path) -> str:
    """agy sends no reply text. Its transcript holds one JSON object per step."""
    parts: list[str] = []
    try:
        lines = path.read_text(encoding="utf-8").splitlines()
    except OSError:
        return ""
    for line in reversed(lines):
        try:
            step = json.loads(line)
        except ValueError:
            continue
        if step.get("source") != "MODEL" or step.get("tool_calls"):
            break
        if step.get("type") == "PLANNER_RESPONSE" and isinstance(step.get("content"), str):
            parts.append(step["content"])
    return "\n".join(reversed(parts))


def _patched(patch: str) -> list[Edit]:
    """The files of one ``*** Begin Patch`` text, with each hunk and its anchor."""
    edits: list[Edit] = []
    kind, anchor, old, new = "", "", [], []  # type: str, str, list[str], list[str]

    def close(at_end: bool = False) -> None:
        if kind == "Update" and (old or new):
            edits[-1].hunks.append(Hunk(anchor, [*old], [*new], at_end))
        elif kind == "Add" and edits:
            edits[-1].content = "\n".join([*new, ""])
        old.clear()
        new.clear()

    for line in patch.splitlines():
        if found := _PATCH_FILE.match(line):
            close()
            kind, anchor = found.group(1), ""
            edits.append(Edit(found.group(2)))
        elif found := _PATCH_MOVE.match(line):
            # The old path goes away and the new one is written.
            edits[-1].source = edits[-1].path
            edits.insert(-1, Edit(edits[-1].path))
            edits[-1].path = found.group(1)
        elif line.startswith(("@@", "*** ")):
            close(line.startswith("*** End of File"))
            anchor = line[3:] if line.startswith("@@ ") else ""
            kind = "" if line.startswith("*** End Patch") else kind
        elif kind and line[:1] in (" ", "-", "+", ""):
            if line[:1] != "+":
                old.append(line[1:])
            if line[:1] != "-":
                new.append(line[1:])
    close()
    return edits

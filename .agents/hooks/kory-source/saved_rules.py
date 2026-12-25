"""Hold a turn once when a saved rule did not reach Kory Source.

Two things are checked when a turn ends: an agent memory file this session wrote
that no ``put_decision`` call recorded, and a reply that says a rule was saved
when no ``put_decision`` call succeeded this turn. The memory itself is never
blocked or changed. After one hold the turn may end, whatever happened, so an
unreachable Kory Source cannot trap a session.

State is one small file per session under ``$XDG_STATE_HOME/kory-source-hooks``.
It holds paths, hashes and times, never memory or reply text.
"""

from __future__ import annotations

import contextlib
import fnmatch
import hashlib
import json
import os
import re
import time
from bisect import bisect_left
from collections.abc import Iterator
from pathlib import Path

from payload import Payload
from shell_commands import operations, parse, scripts

try:
    import fcntl
except ImportError:  # Not on Windows. Two hooks at the same moment may then lose one note.
    fcntl = None  # type: ignore[assignment]

_KEEP_SECONDS = 14 * 24 * 3600
_RECENT_SECONDS = 600
# Generated lists of links to memories, not memories.
_INDEXES = ("MEMORY.md", "hub-*.md")
# Any server can offer a tool of this name, so the name must say that it is Kory's.
KORY = r"(?:claude_ai_)?kory(?:[-_]source)?"
_SAVE_TOOL = re.compile(rf"(?:mcp__?)?{KORY}__?put_decision", re.I)
# Only these client tools pass a call on to the server and tool that their input names.
WRAPPERS = {"call_mcp_tool", "use_tool"}
_RECORD_ID = re.compile(r'"id"\s*:\s*"(?:dec|reg)_[0-9a-f]+"')
_NAMED = re.compile(r"Memory file:[ \t]*(\S[^\n]*?\.(?:md|txt|json))\b")

# --- Does a reply say that a rule was saved? ---------------------------------
_SAVED = r"(?:saved|recorded|stored|remembered|memorized|persisted|logged)"
_RULE = (
    r"(?:rules?|preferences?|instructions?|guidelines?|conventions?|polic(?:y|ies)|memor(?:y|ies))"
)
_THING = r"(?:it|this|that|these|those|your|the|both|all)"
_I = r"(?:\bI(?:['’]ve| have)?(?: now| also| just| already)* |^\W*(?:done\W+|ok(?:ay)?\W+|also )?)"
_SOFT = r"(?:now |also |already |been |successfully )*"
_CLAIMS = [
    re.compile(pattern, re.I)
    for pattern in (
        # "saved your rule for next time"
        rf"\b{_SAVED} your (?:[\w'’-]+ ){{0,4}}{_RULE}\b",
        # "I've recorded this as a standing rule"
        rf"{_I}{_SAVED} {_THING} (?:[\w'’-]+ ){{0,6}}{_RULE}\b",
        # "your rule is now saved"
        rf"\b(?:your|the|this|that|both|all)(?: [\w'’-]+){{0,3}} {_RULE} "
        rf"(?:is|are|was|were|has been|have been) {_SOFT}{_SAVED}\b",
        # "added to memory", "saved it to my memory"
        r"\b(?:saved|added|committed|recorded|stored|wrote|written)(?: [\w'’-]+){0,6} "
        r"(?:to|in) (?:my |your |our |project |agent |long-term |persistent )*memory\b(?! (?:address|buffer|cache))",
        # "saved it for future sessions"
        rf"{_I}{_SAVED} {_THING}(?: [\w'’-]+){{0,4}} for (?:future|next|later|all future)\b",
        # "I'll remember that"
        r"\bI(?:['’]ll| will)(?: now| always)? remember (?:that|this|it|to|your|the)\b",
        # "I recorded your decision in Kory Source", but not a ticket or a plan
        rf"{_I}{_SAVED} (?:it|this|that|(?:your|the)(?: [\w'’-]+){{0,4}} decision)"
        r"(?: [\w'’-]+){0,4} (?:in|to) Kory Source\b",
        rf"\b(?:your|this|that|the)(?: [\w'’-]+){{0,3}} decision (?:is|was|has been) {_SOFT}{_SAVED}\b",
    )
]
_DENIED = re.compile(
    r"\b(?:not|never|no|nothing|cannot|unable|without|if|once|when|whether|before|until)\b|n['’]t\b",
    re.I,
)
# A rule for a tool, such as a lint rule, is code and not a rule the person gave the agent.
_CODE_RULE = re.compile(
    r"\b(?:es)?(?:lint|firewall|css|style|routing|route|alert|validation|build|make|proxy|cache|"
    r"rewrite|redirect|ingress|egress|iptables|cors|robots|gitignore|ruff|sampling)(?:ing)? rules?\b",
    re.I,
)
_FAILED_SAVE = re.compile(
    r"Kory Source[^.\n]*\b(?:fail|could ?n[o'’]t|was ?n[o'’]t|not |unavailable|unreachable|down\b)"
    r"|\b(?:fail\w*|could ?n[o'’]t|not|unable)\b[^.\n]*\bKory Source",
    re.I,
)

_CLOSERS = {'"': '"', "'": "'", "“": "”", "‘": "’", "«": "»"}
_MARKS = "\"“”'‘’«»"
_MASK = {ord(mark): 0xE000 + at for at, mark in enumerate(_MARKS)}
_UNMASK = {masked: mark for mark, masked in _MASK.items()}
# An apostrophe that stands for dropped characters: '90s, 'twas. It closes nothing, and opens a
# quotation only when that ends after a sentence: '90 seconds passed. I saved your rule.'
_DROPPED = re.compile(r"(?<!\w)['‘’](?:\d\ds?|tis|twas|twere|til|em)(?![\w'’])", re.I)


def _mask_code(line: str) -> str:
    """``line`` with the quote marks inside inline code masked.

    A code span ends at the next run of backticks as long as the run that opened it.
    """
    runs = [found.span() for found in re.finditer(r"`+", line)]
    closing: dict[int, list[int]] = {}
    for start, end in runs:
        closing.setdefault(end - start, []).append(start)
    parts, at = [], 0
    for start, end in runs:
        if start < at:
            continue
        slash = start
        while slash > at and line[slash - 1] == "\\":
            slash -= 1
        if (start - slash) % 2:
            start += 1  # An escaped backtick opens nothing.
        same = closing.get(end - start, [])
        following = bisect_left(same, end)
        if start == end or following == len(same):
            continue
        close = same[following]
        parts += [line[at:end], line[end:close].translate(_MASK)]
        at = close
        # Step over the closing run, so it cannot open a span.
        parts.append(line[at : at + end - start])
        at += end - start
    return "".join([*parts, line[at:]])


def _hide_quoted_line(line: str) -> str:
    """One line for ``_hide_quoted``. Reads each character a fixed number of times."""
    line = _mask_code(line)
    size = len(line)
    dropped = {found.start() for found in _DROPPED.finditer(line)}

    def word(at: int) -> bool:
        return 0 <= at < size and (line[at].isalnum() or line[at] == "_")

    def opens(at: int) -> bool:
        if word(at - 1) or (at and line[at - 1] in "\"“‘'"):
            return False
        return line[at] not in "\"'" or (at + 1 < size and not line[at + 1].isspace())

    def closes(at: int) -> bool:
        if word(at + 1) or (at + 1 < size and line[at + 1] in "\"”’'"):
            return False
        return line[at] not in "\"'" or not line[at - 1].isspace()

    escaped, slashes = [], 0
    for char in line:
        escaped.append(slashes % 2 == 1)
        slashes = slashes + 1 if char == "\\" else 0

    # From the right, so the nearest closing mark is known at each opening one. An escaped mark
    # pairs only with an escaped one, so it is plain content inside an ordinary quotation.
    ends: dict[int, int] = {}
    nearest: dict[tuple[str, bool], int] = {}
    for at in range(size - 1, -1, -1):
        char = line[at]
        if char in _CLOSERS and opens(at):
            end = nearest.get((_CLOSERS[char], escaped[at]))
            if end is not None and closes(end) and (at not in dropped or line[end - 1] in ".!?…"):
                ends[at] = end
        inside_word = at in dropped or (word(at - 1) and word(at + 1))
        if char in '"”»' or (char in "'’" and not inside_word):
            nearest[char, escaped[at]] = at

    parts, done = [], 0
    for at in sorted(ends):
        if at < done:
            continue
        inner = line[at + 1 : ends[at]].strip()
        hidden = "x" * (ends[at] + 1 - at) if re.search(r"\s", inner) else inner
        parts += [line[done:at], hidden]
        done = ends[at] + 1
    return "".join([*parts, line[done:]]).translate(_UNMASK)


def _hide_quoted(text: str) -> str:
    """``text`` with each phrase between quote marks on one line as one meaningless word.

    That word is as long as the phrase, so a "not" before the phrase comes no closer to a claim
    after it. A single quoted word stays: ``I "saved" your rule`` is a claim. A mark inside a
    word (I've) or after a digit (27") opens nothing, and neither does one inside inline code.
    """
    return "\n".join(_hide_quoted_line(line) for line in text.split("\n"))


def claims_saved_rule(reply: str) -> bool:
    """Whether ``reply`` tells the person that a rule or memory was saved.

    Code blocks, block quotes and phrases in quote marks are skipped. Inline code is not.
    So is a reply that says the Kory Source save failed, because it is honest about it.
    """
    text = re.sub(r"(?ms)^\s*(```|~~~).*?^\s*\1[^\n]*$", "", reply)
    lines = [line for line in text.splitlines() if not line.lstrip().startswith(">")]
    text = "\n".join(lines).replace("**", "")
    if _FAILED_SAVE.search(text.replace("`", "")):
        return False
    text = _hide_quoted(text).replace("`", "")
    for sentence in re.split(r"(?<=[.!?;:])\s+|\n+|,\s+(?=but\b)", text):
        for pattern in _CLAIMS:
            found = pattern.search(sentence)
            if not found or _CODE_RULE.search(found.group()) or sentence.rstrip().endswith("?"):
                continue
            if not _DENIED.search(sentence[max(0, found.start() - 30) : found.end()]):
                return True
    return False


# --- Which files are agent memories? -----------------------------------------
def _home(variable: str, default: str) -> Path:
    value = os.environ.get(variable)
    return Path(value).expanduser() if value else Path.home() / default


def _memory_folders(cwd: str) -> list[Path]:
    codex, grok = _home("CODEX_HOME", ".codex"), _home("GROK_HOME", ".grok")
    config = Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config")
    agy = [Path.home() / ".gemini" / name for name in ("antigravity-cli", "antigravity")]
    found = [codex / "memories", codex / "memories_v2", grok / "memory-v2", grok / "memory"]
    found += [folder / "knowledge" for folder in agy]
    found += [Path(cwd) / ".claude" / name for name in ("agent-memory", "agent-memory-local")]
    for settings in {_home("CLAUDE_CONFIG_DIR", ".claude"), Path.home() / ".claude"}:
        with contextlib.suppress(OSError, ValueError, AttributeError):
            value = json.loads((settings / "settings.json").read_text()).get("autoMemoryDirectory")
            if isinstance(value, str) and value.strip():
                found.append(Path(value.strip()).expanduser())
    return found + _kory_folders(cwd, config)


def _kory_folders(cwd: str, config: Path | None = None) -> list[Path]:
    config = config or Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config")
    shared = [config / name / "memory" for name in ("kory", "goose")]
    return shared + [Path(cwd) / name / "memory" for name in (".kory", ".goose")]


def memory_path(path: str, cwd: str) -> str | None:
    """The full path of an agent memory file, or None for any other file."""
    file = os.path.normpath(os.path.join(cwd, os.path.expanduser(path)))
    name = os.path.basename(file)
    if not name.endswith((".md", ".txt")) and name != "metadata.json":
        return None
    if any(fnmatch.fnmatchcase(name, index) for index in _INDEXES):
        return None
    folders = _memory_folders(cwd)
    if re.search(r"/projects/[^/]+/memory/", file.replace(os.sep, "/")):
        # Claude Code: <config folder>/projects/<project>/memory/. Other folders may look the same.
        folders += [_home("CLAUDE_CONFIG_DIR", ".claude"), Path.home() / ".claude"]
    real = os.path.realpath(file)
    for folder in folders:
        inside = real.startswith(os.path.realpath(folder) + os.sep)
        if inside or file.startswith(f"{folder}{os.sep}"):
            return file
    return None


def _names(text: str, path: str) -> bool:
    """Whether ``text`` has the file name of ``path``, and not only as part of a longer name."""
    name = re.escape(os.path.basename(path))
    return bool(re.search(rf"(?<![\w.-]){name}(?![\w-]|\.\w)", text))


def _digest(path: str) -> str | None:
    try:
        return hashlib.sha256(Path(path).read_bytes()).hexdigest()
    except OSError:
        return None


def _written(payload: Payload, cwd: str) -> list[str]:
    """The memory files this finished tool call wrote."""
    paths = [edit.path for edit in payload.edits if not edit.removes]
    base = payload.cwd or cwd
    if command := payload.command:
        base = payload.command_cwd or cwd
        targets = operations(command, base)
        paths += [os.path.join(f, p) for mode, p, f in targets if mode in ("write", "append")]
        # A script writes by itself, so take a memory path it names that changed just now.
        # Other programs, such as cat, only read the paths that are not in the targets.
        named = r"[~/][^\s'\"`;|&<>()]*\.(?:md|txt|json)\b"
        for path in re.findall(named, "\n".join(scripts(command))):
            with contextlib.suppress(OSError):
                if time.time() - Path(path).expanduser().stat().st_mtime < _RECENT_SECONDS:
                    paths.append(path)
    elif payload.client == "kory" and re.match(r"memory__(?!retrieve|remove)", payload.tool):
        # The memory tool of the kory CLI picks the file itself: the last to change in its folder.
        # The call does not say which folder. A time in the future is not from this call.
        for folder in _kory_folders(base):
            changed = {}
            for file in folder.glob("*.txt"):
                with contextlib.suppress(OSError):
                    at = file.stat().st_mtime
                    if 0 <= time.time() - at < 60:
                        changed[str(file)] = at
            paths += [path for path, at in changed.items() if at == max(changed.values())]
    found = (memory_path(path, base) for path in paths)
    return list(dict.fromkeys(path for path in found if path and os.path.isfile(path)))


# --- Did a put_decision call succeed? ----------------------------------------
def save_arguments(payload: Payload) -> str | None:
    """The text a ``put_decision`` call sent to Kory Source, or None for any other call."""
    if _SAVE_TOOL.fullmatch(payload.tool):
        return _strings(payload.input)
    # A client may call every MCP tool through one tool that takes the name as input.
    wrapped = payload.input if payload.tool in WRAPPERS else {}
    given = {key.lower().replace("_", ""): value for key, value in wrapped.items()}
    name = next((given[key] for key in ("toolname", "name") if key in given), None)
    server = next((given[key] for key in ("servername", "server") if key in given), None)
    if isinstance(name, str) and (server is None or _is_kory(server)):
        full = _SAVE_TOOL.fullmatch(name)
        if full or server is not None and name == "put_decision":
            return _strings(payload.input)
    for command in parse(payload.command or "", {}):
        if "mcp-call" in command.words[1:4] and "put_decision" in command.words:
            # `kory mcp-call <server> <tool>`. With `--url`, the name says nothing about the server.
            server = command.words[command.words.index("put_decision") - 1]
            other = any(re.match(r"--url(?:=|$)", word) for word in command.words)
            if _is_kory(server) and not other:
                return "\n".join(command.words)
    return None


def _is_kory(server: object) -> bool:
    return isinstance(server, str) and bool(re.fullmatch(KORY, server, re.I))


def _strings(value: object) -> str:
    if isinstance(value, dict):
        value = list(value.values())
    if isinstance(value, list):
        return "\n".join(_strings(item) for item in value)
    return value if isinstance(value, str) else ""


def succeeded(payload: Payload) -> bool:
    """Whether the save was stored. Anything unclear counts as a failure."""
    if payload.data.get("error"):
        return False
    if payload.client == "kory" and payload.result is None:
        # The kory CLI sends no result, and fires this event only for a call that worked.
        # A shell call that worked says nothing about the save inside it.
        return not payload.command
    return _stored(payload.result)


def _stored(value: object, depth: int = 0) -> bool:
    if depth > 8:
        return False
    if isinstance(value, str):
        with contextlib.suppress(ValueError, RecursionError):
            parsed = json.loads(value)
            return not isinstance(parsed, str) and _stored(parsed, depth + 1)
        return bool(_RECORD_ID.search(value)) and '"isError":true' not in value.replace(" ", "")
    if isinstance(value, list):
        return any(_stored(item, depth + 1) for item in value)
    if not isinstance(value, dict):
        return False
    if value.get("isError") or value.get("is_error") or value.get("error"):
        return False
    record = value.get("object", value)
    if isinstance(record, dict) and re.match(r"(?:dec|reg)_", str(record.get("id", ""))):
        return True
    nested = ("structuredContent", "content", "text", "result", "stdout", "output", "Ok")
    return any(_stored(value[key], depth + 1) for key in nested if key in value)


# --- Session state ------------------------------------------------------------
def _state_folder() -> Path:
    base = os.environ.get("XDG_STATE_HOME") or Path.home() / ".local" / "state"
    return Path(base) / "kory-source-hooks"


@contextlib.contextmanager
def _open(name: str) -> Iterator[dict]:
    """The state in ``name``, saved again when the block ends without an error."""
    folder = _state_folder()
    folder.mkdir(parents=True, exist_ok=True, mode=0o700)
    file = folder / (hashlib.sha256(name.encode()).hexdigest()[:32] + ".json")
    # One lock per file: a turn end reads the activity note while it holds its own session.
    with file.with_suffix(".lock").open("w") as lock:
        if fcntl:
            fcntl.flock(lock, fcntl.LOCK_EX)
        try:
            data = json.loads(file.read_text())
        except (OSError, ValueError):
            data = {}
        yield data
        temporary = file.with_suffix(f".{os.getpid()}.tmp")
        temporary.write_text(json.dumps(data))
        os.replace(temporary, file)


def _prune() -> None:
    for file in _state_folder().glob("*.*"):
        with contextlib.suppress(OSError):
            if time.time() - file.stat().st_mtime > _KEEP_SECONDS:
                file.unlink()


def _note(root: Path) -> None:
    """Tell a kory CLI session that an agent it runs in this repository saved or was held."""
    with _open(f"activity:{root}") as activity:
        activity["at"] = time.time()


def start_turn(payload: Payload) -> None:
    if payload.session:
        with _open(payload.session) as session:
            session["held"] = False
            session["started"] = time.time()
        _prune()


def after_tool(payload: Payload, root: Path) -> None:
    """Note a memory file this call wrote, or a decision it saved."""
    if not payload.session:
        return
    cwd = payload.cwd or str(root)
    text = save_arguments(payload)
    saved = text is not None and succeeded(payload)
    written = _written(payload, cwd)  # One shell call can write a memory and save a decision.
    if not (saved or written or payload.client == "kory"):
        return
    with _open(payload.session) as session:
        session["tools"] = True
        pending = session.setdefault("pending", [])
        recorded = session.setdefault("recorded", {})
        early = session.setdefault("early", [])
        for path in written:
            if os.path.basename(path) in early:
                # The decision was saved first and named this file.
                early.remove(os.path.basename(path))
                recorded[path] = _digest(path)
            elif path not in pending:
                pending.append(path)
        if saved:
            session["saved"] = True
            named = [path for path in pending if _names(str(text), path)]
            for path in named:
                recorded[path] = _digest(path)
            known = {os.path.basename(path) for path in named}
            early += [n for n in map(os.path.basename, _NAMED.findall(str(text))) if n not in known]
    if saved:
        _note(root)


def _message(paths: list[str], claimed: bool) -> str:
    lines = []
    if paths:
        lines.append("These agent memories were saved with no Kory Source record:")
        lines += [f"- {path}" for path in paths]
    if claimed:
        lines.append(
            "The reply claims a saved rule, but no `put_decision` call succeeded in this turn."
        )
    return "\n".join(
        [
            *lines,
            "",
            "Before you finish:",
            "1. Call the Kory Source `put_decision` tool once for each rule. State the rule in one "
            "plain sentence. For a memory file, put `Memory file: <file name>` on its own line of "
            "the body. Pass the person's exact words as `quote` only if they said them in this "
            "chat. Otherwise leave `quote` out.",
            "2. If the call works, tell the person the rule is in Kory Source.",
            "3. If the call fails or the tool is missing, keep the memory file, say in one plain "
            "line that the Kory Source save failed, and finish. Do not retry, and do not ask the "
            "person about it.",
            "If a rule already has a record, do not save it again. Name that record instead.",
            "This check holds a turn only once.",
        ]
    )


def end_turn(payload: Payload, root: Path) -> str | None:
    """Why this turn must go on, or None. A reason is returned only once it is on disk."""
    if not payload.session:
        return None  # Nothing can remember the hold, so a hold could repeat for ever.
    with _open(payload.session) as session:
        reason = _hold(payload, root, session)
        if reason is None:
            session.update(saved=False, tools=False, early=[])
            if payload.turn_flag is None:
                session["held"] = False
    if reason:
        _note(root)
    return reason


def _hold(payload: Payload, root: Path, session: dict) -> str | None:
    if not payload.finished:
        session["held"] = False
        return None
    if payload.turn_flag is False:
        session["held"] = False  # The client says this is the first end of a new turn.
    if session.get("held"):
        return None
    recorded, asked = session.get("recorded", {}), session.setdefault("asked", {})
    open_files = {}
    for path in session.get("pending", []):
        digest = _digest(path)
        if digest and digest not in (recorded.get(path), asked.get(path)):
            open_files[path] = digest
    session["pending"] = []
    claimed = not session.get("saved") and claims_saved_rule(payload.reply)
    if claimed and payload.client == "kory" and not session.get("tools"):
        # The kory CLI may run another agent CLI, whose own hooks saw the tool calls and checked
        # the reply. Its answer repeats here, together with the text from before a hold.
        with _open(f"activity:{root}") as activity:
            claimed = activity.get("at", 0) < session.get("started", time.time() - 3600)
    if not open_files and not claimed:
        return None
    asked.update(open_files)
    session["held"] = True
    return _message(sorted(open_files), claimed)

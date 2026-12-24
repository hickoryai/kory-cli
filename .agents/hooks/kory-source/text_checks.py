"""Refuse to offer or file a plan or ticket that Kory Source has not checked.

Four actions are held until every text in them has a clean check in this
session: a question that offers ``Create EPIC``, a ``createEpic`` request, a
request to the agent tickets route, and an issue the Linear CLI creates. The
check is the agent's own ``check_text_decisions`` call, read from its result.

A text that could not be checked may be filed only when the owner saw all of it,
marked as not checked, and picked the option that files it. An agent never files
unchecked text by itself.

A worker's plan report is never refused. The agent is only told when the report's
``Plan check:`` line is missing or is not what the check said.

State holds hashes, kinds, ticket and job ids, verdicts and decision ids, never plan or ticket text.
A judge's prompt is the one exception. It is in a private file of its own until
the check is over, so that a separate judge reads the exact words.
"""

from __future__ import annotations

import contextlib
import hashlib
import itertools
import json
import os
import re
import stat
import time
from collections.abc import Iterator
from pathlib import Path
from posixpath import normpath
from urllib.parse import unquote

from payload import Payload
from saved_rules import KORY, WRAPPERS, _open, _state_folder
from shell_commands import SHELLS, UNKNOWN, Run, Unreadable, runs, scripts

_CHECK = r"(check_text_decisions|complete_text_decision_check)"
_KORY_CHECK = re.compile(rf"(?:mcp__?)?{KORY}__?{_CHECK}", re.I)
# Only these client tools ask the owner.
_ASKERS = {"askuserquestion", "request_user_input", "ask_user_question", "ask_question"}
_JOB = re.compile(r"txt_[0-9a-f]{8,64}")
_WORK = re.compile(r"wrk_[0-9a-f]+_(?:[0-9a-f]+|s|r)")
_PROMPT_SECONDS = 2 * 60 * 60  # As long as Kory Source keeps a check nobody continues.
_REPORT = re.compile(r"/api/agent/report/?(?:[?#].*)?$")
_RESULT = re.compile(r"^\W*Plan check:[ \t]*(clean|findings|not checked)\b([^\n]*)", re.I | re.M)
_COUNTS = re.compile(r"(\d+) of (\d+)")
_SAID = {"clean": "clean", "failed": "findings"}
# Claude Code gives a hook only this message when a result is too large to show.
_SAVED_TO = re.compile(r"[Oo]utput has been saved to (/[^\n]+?\.(?:txt|json))\.?(?:\n|$)")
_OFFER = "create epic"
_FILE = "file as shown"
_SHOWN = re.compile(r"^#{1,6}[ \t]+Not checked:[ \t]*(\S.*?)[ \t]*$", re.I | re.M)
_PLAN = re.compile(r"^#{1,6}[ \t]+Plan to approve\b[^\n]*$", re.I | re.M)
_PREVIEW = re.compile(r"\?preview=([\w-]+)/(\w[\w.-]*\.md)\b")
_PLAN_FILE = re.compile(r"(?<![\w./~-])((?:~?/|\.{1,2}/)?[\w.-]+(?:/[\w.-]+)*\.md)\b")
# A relay can answer for an owner who is away, and says so.
_NOT_OWNER = re.compile(r"\bunattended\b|\bnot the owner\b", re.I)
_ROUTE = re.compile(r"/api/agent/(tickets?)$")
_MUTATION = re.compile(r"\bissue(?:Batch)?Create\b")
_SENDS = re.compile(
    r"urlopen|requests\.|httpx\.|http\.client|fetch\(|subprocess|os\.system|exec\w*\(|spawn\w*\("
    r"|\bsocket\b|\.request\(|aiohttp|urllib3|axios|XMLHttpRequest|Net::HTTP|LWP|HTTP::Tiny"
    r"|require\(['\"](?:node:)?(?:net|https?|undici)['\"]\)"
)
# Two strings next to each other, or joined with a plus.
_JOINED = re.compile(r"""(['"])\s*\+?\s*[bfru]{0,2}\1""")
_IN_SCRIPT = re.compile(
    r"/api/agent/tickets\b|createEpic|linear['\",\s]+(?:issue|i)['\",\s]+create\b"
    r"|linear['\",\s]+api\b.*\bissue(?:Batch)?Create\b",
    re.S,
)
_SEND_CLIENTS = {"wget", "http", "https", "xh", "xhs", "curlie"}
_FINDINGS = 10
_CURL_VALUES = set("AbcCdDeEFhHKmoPQrtTuUwxXyYz")
_CURL_LONG = re.compile(
    r"--(?:header|user|user-agent|max-time|connect-timeout|output|write-out|cookie|cookie-jar|"
    r"retry|retry-delay|retry-max-time|referer|proxy|cacert|cert|key|resolve|unix-socket|"
    r"oauth2-bearer|proxy-user|proxy-header|aws-sigv4|capath|cert-type|key-type|pass|ciphers|"
    r"interface|limit-rate|max-redirs|max-filesize|netrc-file|output-dir|dump-header|range|"
    r"etag-save|etag-compare|trace|trace-ascii|stderr|connect-to|noproxy|proto|variable)"
)
# The only lines a config file may hold. After a dash, "=" and ":" are part of the option.
_NAMES = (
    r"header|user|user-agent|oauth2-bearer|cookie|cacert|cert|key|netrc|netrc-file|insecure|"
    r"silent|show-error|fail|location|compressed|max-time|connect-timeout|retry|retry-delay"
)
_CURL_HARMLESS = re.compile(
    rf"(?:(?:{_NAMES})(?=[\s=:]|$)|(?:--(?:{_NAMES})|-[HuAbEksSfLm])(?=\s|$))"
)
_TICKET = re.compile(r"[A-Z][A-Z0-9]*-[0-9]+", re.I)
_TICKET_WORDS = ("createEpic", "title", "body", "description", "children", "epic")

HOW_TO_CHECK = (
    "Call the Kory Source `check_text_decisions` tool with the exact text, `ticket` set to the "
    "ticket it belongs to, and `kind` set to `plan` or `ticket`. A ticket's text is its title, a "
    "blank line, then its body. Finish the job with `complete_text_decision_check`. Any later "
    "change to the text needs a new check."
)
HOW_TO_ASK = (
    "If the check cannot run or finish, show the owner every text in full in the text of one "
    "structured question, not in an option's `preview`. Start each text with its own line, `### Not checked: plan` or "
    "`### Not checked: <ticket title>`, and put nothing else after it. Offer `Create EPIC` or `File as shown` as an "
    "option that is neither first nor recommended. Only that pick by the owner lets you file, and "
    "only the texts shown."
)
NO_PICK = (
    "This CLI does not give its hooks the owner's answer, so text without a clean check cannot be "
    "filed from here. File it from Claude Code."
)


# --- Texts --------------------------------------------------------------------
def _clean(text: str) -> str:
    return text.replace("\r\n", "\n").strip()


def digest(text: str) -> str:
    return hashlib.sha256(_clean(text).encode("utf-8", "replace")).hexdigest()


def ticket_id(value: object) -> str:
    """The ticket ``value`` names, or "" when it names none that a check could name too."""
    value = value.strip() if isinstance(value, str) else ""
    return value.upper() if _TICKET.fullmatch(value) else ""


def _about(checks: dict, texts: list[str], kind: str, ticket: str = "") -> list[dict]:
    """The checks of one of ``texts`` as this ``kind``, for ``ticket`` when it is known.

    Without a known ticket, a finding for any ticket comes before a clean check for another.
    """
    keys = {digest(text) for text in texts}
    found = []
    for key, check in checks.items():
        of, _, rest = key.partition(":")
        named, _, text = rest.rpartition(":")
        if text in keys and of == kind and (not ticket or named == ticket):
            found.append(check)
    return sorted(found, key=lambda check: check.get("verdict") != "failed")


def ticket_text(title: object, body: object) -> str:
    """The one text a ticket is checked as."""
    if not isinstance(title, str) or not title.strip():
        raise Unreadable("a ticket in it has no title that can be read")
    if body is not None and not isinstance(body, str):
        raise Unreadable(f"the body of {title.strip()!r} is not text")
    text = _clean(f"{title.strip()}\n\n{(body or '').strip()}")
    if UNKNOWN in text:
        raise Unreadable("a title or body in it is built by the shell")
    return text


def _strings(value: object) -> Iterator[str]:
    if isinstance(value, str):
        yield value
    elif isinstance(value, (dict, list)):
        for item in value.values() if isinstance(value, dict) else value:
            yield from _strings(item)


def _get(data: object, *names: str) -> object:
    """The value under one of ``names``, in any letter case."""
    if isinstance(data, dict):
        for key, value in data.items():
            if isinstance(key, str) and key.lower() in names and value is not None:
                return value
    return None


def _loaded(value: object) -> object:
    if isinstance(value, str) and value.lstrip()[:1] in ("{", "["):
        try:
            return json.loads(value)
        except (ValueError, RecursionError):
            return value
    return value


# --- What did the check say? ---------------------------------------------------
def _check_call(payload: Payload) -> tuple[str, dict] | None:
    """The check tool this call used and what it was given, also through a wrapper tool."""
    if found := _KORY_CHECK.fullmatch(payload.tool):
        return found.group(1).lower(), payload.input
    if payload.tool not in WRAPPERS:
        return None
    named = _get(payload.input, "toolname", "tool_name", "name")
    server = _get(payload.input, "servername", "server_name", "server")
    given = _loaded(_get(payload.input, "arguments", "args", "tool_input", "toolinput"))
    if not isinstance(named, str) or not isinstance(given, dict):
        return None
    found = _KORY_CHECK.fullmatch(named)
    if server is not None:
        ours = isinstance(server, str) and re.fullmatch(KORY, server, re.I)
        found = (found or re.fullmatch(_CHECK, named)) if ours else None
    return (found.group(1).lower(), given) if found else None


def _saved_result(payload: Payload, message: str) -> object:
    """The result Claude Code wrote to a file of this session, or None."""
    found, transcript = _SAVED_TO.search(message), payload.data.get("transcript_path")
    if not found or not isinstance(transcript, str):
        return None
    file = os.path.realpath(found.group(1))
    if not file.startswith(os.path.realpath(os.path.splitext(transcript)[0]) + os.sep):
        return None
    return _loaded(Path(file).read_text(encoding="utf-8"))


def _result(payload: Payload, value: object, depth: int = 0) -> dict | None:
    """The check's own answer inside a tool result."""
    if depth > 8:
        return None
    if isinstance(value, str):
        parsed = _loaded(value)
        if isinstance(parsed, str):
            parsed = _saved_result(payload, parsed)
        return None if isinstance(parsed, str) else _result(payload, parsed, depth + 1)
    if isinstance(value, list):
        return next((r for item in value if (r := _result(payload, item, depth + 1))), None)
    if not isinstance(value, dict) or value.get("isError") or value.get("is_error"):
        return None
    if "decision_check" in value:
        return value
    nested = ("structuredContent", "content", "text", "result", "output", "Ok")
    return next((r for k in nested if (r := _result(payload, value.get(k), depth + 1))), None)


def _whole(value: object) -> bool:
    return type(value) is int and value > 0


def _verdict(result: dict) -> tuple[str, list]:
    """``clean``, ``failed`` or ``unchecked``, and each finding without its wording."""
    check = result.get("decision_check")
    if not isinstance(check, dict):
        return "unchecked", []
    contradictions, cited = check.get("contradictions"), check.get("agent_requirements")
    found = []
    for rows, cites in ((contradictions, False), (cited, True)):
        for row in rows if isinstance(rows, list) else []:
            row = row if isinstance(row, dict) else {}
            clause = str(row.get("text_clause") or "")
            relation = "cites" if cites else str(row.get("relation") or "contradicts")
            found.append([relation, str(row.get("decision_id") or ""), digest(clause), len(clause)])
    more = [result.get(f"{name}_remaining") for name in ("contradictions", "agent_requirements")]
    if found or any(map(_whole, more)):
        return "failed", found
    scope = check.get("scope")
    clean = (
        result.get("state") == "succeeded"
        and result.get("next_result_offset") is None
        and "item_fragment" not in result
        and check.get("status") == "ran"
        and check.get("complete") is True
        and _whole(check.get("total"))
        and check.get("checked") == check.get("total")
        and check.get("chain_trusted") is True
        and isinstance(scope, dict)
        and scope.get("status") == "ran"
        and contradictions == []
        and cited == []
    )
    return ("clean" if clean else "unchecked"), []


def after_tool(payload: Payload, cwd: str) -> str | None:
    """Note what a check said, or that the owner picked to file the texts a question showed.

    Returns what the agent should know: where a judge's prompt is, or what a plan report lacks.
    """
    drop_prompts()
    if not payload.session:
        return None
    if call := _check_call(payload):
        try:
            _note_check(payload, *call)
        finally:
            told = _save_prompt(payload, *call)
        return told
    if payload.command is not None:
        return _report_note(payload, cwd)
    # Any other tool can return anything, so only the client's question tool counts.
    if payload.tool.lower() in _ASKERS and (texts := _picked(payload)):
        with _open(payload.session) as session:
            picked = session.setdefault("picked", [])
            picked += [key for key in map(digest, texts) if key not in picked]
    return None


def _note_check(payload: Payload, tool: str, given: dict) -> None:
    result = None if payload.data.get("error") else _result(payload, payload.result)
    if result is None:
        return
    job = result.get("id")
    job = job if isinstance(job, str) and _JOB.fullmatch(job) else None
    with _open(payload.session) as session:
        jobs, checks = session.setdefault("jobs", {}), session.setdefault("checks", {})
        text = given.get("text")
        if tool == "check_text_decisions":
            if not isinstance(text, str) or not text.strip():
                return
            kind = str(given.get("kind") or "plan").strip().lower()
            key = f"{kind}:{ticket_id(given.get('ticket'))}:{digest(text)}"
            if job:
                # Only the newest job speaks for a text. A late page of an older one is dropped.
                for old_job in [name for name, of in jobs.items() if of == key and name != job]:
                    del jobs[old_job]
                jobs[job] = key
        elif job and job == given.get("job_id") and job in jobs:
            key = jobs[job]
        else:
            return
        verdict, found = _verdict(result)
        said = result.get("decision_check")
        counts = [said.get("checked"), said.get("total")] if isinstance(said, dict) else []
        before = checks.get(key, {})
        if verdict == "failed":
            old = before.get("found", []) if before.get("job") == job else []
            found = [*old, *(row for row in found if row not in old)]
            checks[key] = {"verdict": verdict, "found": found, "job": job, "counts": counts}
        elif (
            not before
            # A clean page cannot clear a finding on another page of the same job.
            or verdict == "clean"
            and (before.get("verdict") != "failed" or before.get("job") != job)
            # A new check takes the place of an older clean one before it has finished.
            # A call that returned no job says nothing about the text.
            or tool == "check_text_decisions"
            and job
            and before.get("verdict") == "clean"
            and before.get("job") != job
        ):
            checks[key] = {"verdict": verdict, "job": job, "counts": counts}


# --- The judge's prompt --------------------------------------------------------------------
def _prompt_folder() -> Path:
    """The private folder of prompt files. Raises when others could read what is in it."""
    folder = _state_folder() / "judge-prompts"
    folder.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    with contextlib.suppress(FileExistsError):
        folder.mkdir(mode=0o700)
    known = folder.lstat()
    owner = os.getuid() if hasattr(os, "getuid") else known.st_uid
    if not stat.S_ISDIR(known.st_mode) or known.st_mode & 0o077 or known.st_uid != owner:
        raise OSError(f"{folder} is not a private folder of this user")
    real = folder.resolve()
    if any((above / ".git").exists() for above in real.parents):
        raise OSError(f"{folder} is inside a git checkout")
    shown = os.environ.get("KORY_CODE_ROOT")
    if shown and Path(shown).resolve() in real.parents:
        raise OSError(f"{folder} is inside a folder that is shown to others")
    return folder


def _prompt_owner(session: str) -> str:
    return digest(session)[:16]


def drop_prompts(session: str = "", job: str = "") -> None:
    """Delete this session's prompt files, or those of ``job``, and every one left behind."""
    mine = f"{_prompt_owner(session)}-{job}" if session else None
    folder = _state_folder() / "judge-prompts"
    if folder.is_symlink():
        return
    with contextlib.suppress(OSError):
        for file in folder.iterdir():
            with contextlib.suppress(OSError):
                ours = mine is not None and file.name.startswith(mine)
                if ours or time.time() - file.lstat().st_mtime > _PROMPT_SECONDS:
                    file.unlink()


def _save_prompt(payload: Payload, tool: str, given: dict) -> str | None:
    """Keep the one prompt this call handed out in a file, and say where. Drop any other."""
    result = None if payload.data.get("error") else _result(payload, payload.result)
    job = (result or {}).get("id") or given.get("job_id")
    if not isinstance(job, str) or not _JOB.fullmatch(job):
        return None
    if tool == "check_text_decisions" and result:
        # A new check of a text takes the place of its older ones.
        with _open(payload.session) as session:
            jobs = dict(session.get("jobs", {}))
        for old in _kept(payload.session) - set(jobs):
            drop_prompts(payload.session, old)
    items = (result or {}).get("pending_work")
    item = items[0] if isinstance(items, list) and items and isinstance(items[0], dict) else {}
    prompt, work = item.get("prompt"), item.get("work_id")
    if not isinstance(prompt, str) or not isinstance(work, str) or not _WORK.fullmatch(work):
        drop_prompts(payload.session, job)
        return None
    name = f"{_prompt_owner(payload.session)}-{job}-{work}.txt"
    drop_prompts(payload.session, job)
    judge = "Give it to a separate delegate, never judge your own text, and send back its answer."
    try:
        path = _prompt_folder() / name
        # Private from the first moment. An existing file or link is never written to.
        file = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(file, "w", encoding="utf-8", newline="") as out:
            out.write(prompt)
    except OSError as exc:
        drop_prompts(payload.session, job)  # Perhaps only half of it was written.
        why = str(exc) if exc.errno is None else type(exc).__name__
        return f"The judge prompt {work} was not saved to a file: {why}. {judge}"
    return (
        f"The judge prompt {work} is in {path}, word for word. {judge} Tell the delegate to read "
        "the whole file and do only what it says. The file is deleted when the check moves on or "
        "your turn ends. Do not copy it."
    )


def _kept(session: str) -> set[str]:
    """The jobs of ``session`` that still have a prompt file."""
    mine = _prompt_owner(session) + "-"
    names = [file.name for file in (_state_folder() / "judge-prompts").glob(mine + "*")]
    return {name[len(mine) :].split("-")[0] for name in names}


# --- A worker's plan report ------------------------------------------------------------------
def _reported(command: str, cwd: str) -> list[str]:
    """The text of each report ``command`` sent. Raises when one cannot be read."""
    found = []
    for run in runs(command, cwd):
        if os.path.basename(run.words[0]) != "curl" or not any(map(_REPORT.search, run.words)):
            continue
        run.settled = True  # The command is over, so its files are as curl read them.
        bodies = []
        args = iter(run.words[1:])
        for arg in args:
            name, given, value = arg.partition("=")
            if name == "--json" or name.startswith("--data"):
                bodies.append((name, value if given else next(args, "")))
            elif arg.startswith("-d"):
                bodies.append(("--data", arg[2:] or next(args, "")))
        if len(bodies) != 1:
            raise Unreadable("it has no single JSON body")
        body = _loaded(_sent(run, *bodies[0]))
        summary = _get(body, "summary")
        if not isinstance(summary, str) or UNKNOWN in summary:
            raise Unreadable("its summary is built by the shell")
        found.append(summary)
    return found


def _report_note(payload: Payload, cwd: str) -> str | None:
    """What a plan report lacks. A report that links a pull request is not a plan."""
    command = payload.command or ""
    if "/api/agent/report" not in command or re.search(r"/pull/\d", command):
        return None
    try:
        reports = _reported(command, payload.command_cwd or cwd)
    except Unreadable as exc:
        return (
            f"Kory Source cannot read this report: {exc}. If it is a plan, make sure that it has a "
            "`Plan check:` line. Next time, write the request to a file and send it with "
            "`curl -d @<file>`. Nothing was refused."
        )
    notes = [
        why
        for text in reports
        if not re.search(r"/pull/\d", text) and (why := _lacks(payload, text))
    ]
    if not notes:
        return None
    return (
        f"If this report is a plan: {' '.join(notes)} See `Check your own plan` in the "
        "`create-plan` skill, then report it again. Nothing was refused."
    )


def _lacks(payload: Payload, text: str) -> str | None:
    line = _RESULT.search(text)
    if not line:
        return "it has no `Plan check:` line, so nobody can see whether it was checked."
    said, rest = line.group(1).lower(), line.group(2)
    if said == "not checked" and not re.search(r"[:;(,.-]\s*(?!none compared)[A-Za-z]", rest):
        return "its `Plan check: not checked` line gives no reason."
    if payload.client == "kory" and payload.result is None:
        return None  # An older kory CLI gives its hooks no result to compare with.
    plan = _headed(text)
    if not plan:
        return "it has no `## Plan to approve` heading above the plan, so its result cannot be compared."
    with _open(payload.session) as session:
        checks = session.get("checks", {})
    check = next(iter(_about(checks, _forms(plan), "plan")), {})
    was = _SAID.get(check.get("verdict", ""), "not checked")
    if said != was:
        return f"its line says `{said}`, but for this exact text the last check here says `{was}`."
    counts = check.get("counts") or []
    if was != "not checked" and all(map(_whole, counts)) and len(counts) == 2:
        given = _COUNTS.search(rest)
        if not given or [int(n) for n in given.groups()] != counts:
            return f"its line must say `{counts[0]} of {counts[1]} decisions compared`."
    return None


# --- Questions ------------------------------------------------------------------
class Question:
    def __init__(self, data: dict):
        self.data = data
        options = _loaded(_get(data, "options", "choices"))
        self.options = options if isinstance(options, list) else []
        self.labels = []
        for option in self.options:
            label = option if isinstance(option, str) else _get(option, "label", "title", "value")
            self.labels.append(label if isinstance(label, str) else "")
        # An owner sees these. Any other key, such as an id, can hold text nobody was shown.
        texts = [text for name in ("question", "prompt") for text in _strings(_get(data, name))]
        self.fields = [*texts, *_strings(_get(data, "header")), *_strings(self.options)]
        self.shown = [block for text in texts for block in _blocks(text)]
        self.hidden = any(map(_blocks, _strings(self.options)))

    @property
    def names(self) -> list[str]:
        found = [_get(self.data, name) for name in ("id", "question", "header", "prompt")]
        return [name for name in found if isinstance(name, str)]

    def offers(self, *wanted: str) -> bool:
        return any(_label(label) in wanted for label in self.labels)

    @property
    def pick_is_deliberate(self) -> bool:
        """A client may answer for an absent owner with the first or the recommended option."""
        return self.offers(_OFFER, _FILE) and not any(
            _label(label) in (_OFFER, _FILE) and (at == 0 or "recommended" in label.lower())
            for at, label in enumerate(self.labels)
        )


def _label(label: str) -> str:
    return re.sub(r"\s*\(recommended\)\s*$", "", label.strip(), flags=re.I).casefold()


def _blocks(field: str) -> list[tuple[str, str]]:
    """Each text ``field`` shows under its own ``Not checked`` line."""
    marks = list(_SHOWN.finditer(field))
    stops = [mark.start() for mark in marks[1:]] + [len(field)]
    return [
        (mark.group(1), _clean(field[mark.end() : stop]))
        for mark, stop in zip(marks, stops)  # noqa: B905 - Python 3.9 has no strict
    ]


def questions(payload: Payload) -> list[Question]:
    asked = _loaded(_get(payload.input, "questions"))
    if not isinstance(asked, list):
        asked = [payload.input]
    found = [Question(item) for item in asked if isinstance(item, dict)]
    return [question for question in found if question.options]


def _answers(result: object, question: Question, only: bool) -> list[str]:
    """What was answered to ``question``: Claude Code maps its text, Codex its id."""
    result = _loaded(result)
    if isinstance(result, list):
        return next((a for item in result if (a := _answers(item, question, only))), [])
    if not isinstance(result, dict):
        return []
    answers = _loaded(result.get("answers"))
    if not isinstance(answers, dict):
        nested = ("structuredContent", "content", "text", "result", "output")
        return next((a for k in nested if (a := _answers(result.get(k), question, only))), [])
    value = next((answers[name] for name in question.names if name in answers), None)
    if value is None and only and len(answers) == 1:
        value = next(iter(answers.values()))
    return list(_strings(value))


def _said_with(value: object, depth: int = 0) -> Iterator[str]:
    """Every text of a result except the questions it repeats. An error counts as no owner."""
    value = _loaded(value)
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        if depth > 8 or value.get("isError") or value.get("is_error"):
            yield "not the owner"
            return
        for key, item in value.items():
            if key != "questions":
                yield from _said_with(item, depth + 1)
    elif isinstance(value, list):
        for item in value:
            yield from _said_with(item, depth + 1)


def _picked(payload: Payload) -> list[str]:
    asked = [question for question in questions(payload) if question.shown]
    if not asked or payload.data.get("error"):
        return []
    result = _loaded(payload.result)
    # The names of the answers repeat the question, which may quote anything.
    if any(_NOT_OWNER.search(text) for text in _said_with(result)):
        return []
    texts = []
    only = len(questions(payload)) == 1
    for question in asked:
        answer = [a for a in _answers(result, question, only) if not a.startswith("user_note:")]
        approves = len(answer) == 1 and _label(answer[0]) in (_OFFER, _FILE)
        if approves and question.pick_is_deliberate and question.offers(_label(answer[0])):
            texts += [text for _, text in question.shown]
    return texts


# --- Where is the plan of a Create EPIC offer? ------------------------------------
def _headed(text: str) -> str | None:
    found = _PLAN.search(text)
    return _clean(text[found.start() :]) if found else None


def _forms(text: str) -> list[str]:
    """The text, and the text without a bare ``Plan to approve`` heading above it."""
    first, _, rest = _clean(text).partition("\n")
    bare = re.fullmatch(r"#{1,6}[ \t]+Plan to approve[ \t]*:?[ \t]*", first, re.I)
    return [text, rest] if bare and rest.strip() else [text]


def _read(path: str, folder: str) -> str:
    try:
        return Path(folder, os.path.expanduser(path)).read_text(encoding="utf-8")
    except (OSError, ValueError) as exc:
        raise Unreadable(f"the file {path} cannot be read ({type(exc).__name__})") from None


def _named_files(fields: list[str], folder: str) -> list[tuple[str, str]]:
    text = "\n".join(fields)
    if links := list(dict.fromkeys(_PREVIEW.findall(text))):
        root = os.environ.get("KORY_CODE_ROOT")
        if not root:
            raise Unreadable("the linked plan cannot be found from here: name the file's full path")
        paths = [os.path.join(root, "mocks", *link) for link in links]
        return [(os.path.basename(path), _read(path, folder)) for path in paths]
    names = dict.fromkeys(_PLAN_FILE.findall(text))
    found = [n for n in names if os.path.isfile(os.path.join(folder, os.path.expanduser(n)))]
    return [(name, _read(name, folder)) for name in found]


def _said(entry: dict) -> tuple[str, str]:
    """Who one transcript line is from, and its text. A tool result is from nobody."""
    message = entry.get("message") or entry.get("payload") or entry
    if not isinstance(message, dict):
        return "", ""
    content = message.get("content")
    parts = content if isinstance(content, list) else [{"type": "text", "text": content}]
    kinds = ("text", "output_text", "input_text")
    texts = [
        part["text"]
        for part in parts
        if isinstance(part, dict)
        and part.get("type") in kinds
        and isinstance(part.get("text"), str)
    ]
    role = message.get("role") if texts and not entry.get("isMeta") else ""
    return (role if role in ("user", "assistant") else ""), "\n\n".join(texts)


def _reply(payload: Payload) -> str:
    """This turn's reply, or nothing when the transcript has not caught up with this call.

    Claude Code runs the hook before it writes the message that holds the call.
    An older plan of the same turn must not pass for the one just shown.
    """
    path = payload.data.get("transcript_path")
    call = payload.data.get("tool_use_id")
    if not isinstance(path, str) or not isinstance(call, str) or not call:
        return ""
    try:
        lines = Path(path).read_text(encoding="utf-8", errors="replace").splitlines()
    except OSError:
        return ""
    texts: list[str] = []
    seen = False
    for line in reversed(lines):
        seen = seen or f'"{call}"' in line
        try:
            entry = json.loads(line)
        except ValueError:
            continue
        who, text = _said(entry) if isinstance(entry, dict) else ("", "")
        if who == "user":
            break
        if who:
            texts.append(text)
    return "\n\n".join(reversed(texts)) if seen else ""


def _plans(payload: Payload, question: Question, only: bool) -> list[tuple[str, str]]:
    """The name and text of each plan one offer is about.

    It is in the question, in a file the question names, or in the reply when this is
    the ``only`` offer. A reply does not say which of two offers it is for. A file that only
    the text of a plan names is not a plan.
    """
    fields = [_SHOWN.split(field, maxsplit=1)[0] for field in question.fields]
    inline = [("the plan", plan) for field in fields if (plan := _headed(field))]
    fields = [_PLAN.split(field, maxsplit=1)[0] for field in fields]
    folder = payload.cwd or os.getcwd()
    if found := inline + _named_files(fields, folder):
        return found
    reply = _reply(payload) if only else ""
    if _PREVIEW.search(reply):
        return _named_files([reply], folder)
    plan = _headed(reply)
    return [("the plan", plan)] if plan else []


# --- Which tickets does a shell command file? ----------------------------------
# The name, the checked text and the parent ticket, which is "" when the request names none.
Filed = tuple[str, str, str]


def _entries(body: dict) -> list[Filed]:
    """The name, checked text and parent of each ticket in one request to the tickets route."""

    def one(data: object) -> Filed:
        if not isinstance(data, dict):
            raise Unreadable("a ticket in it is not an object")
        words, more = data.get("body"), data.get("description")
        if words and more and words != more:
            raise Unreadable("a ticket in it has a body and a different description")
        words = words or more
        text = ticket_text(data.get("title"), words)
        parent = ticket_id(data.get("parentId")) or ticket_id(body.get("parentId"))
        return str(data["title"]).strip(), text, parent

    children = body.get("children")
    if children is not None and not isinstance(children, list):
        raise Unreadable("its children are not a list")
    epic = [one(body["epic"])] if isinstance(body.get("epic"), dict) else []
    own = ("title", "body", "description")
    if children is None and not epic or any(body.get(key) for key in own):
        epic.append(one(body))
    return epic + [one(child) for child in children or []]


def _request(raw: str, route: str) -> list[Filed]:
    try:
        body = json.loads(raw)
    except ValueError:
        raise Unreadable("its body is not JSON that can be read before the shell runs") from None
    if not isinstance(body, dict):
        raise Unreadable("its body is not an object")
    if "createEpic" in body:
        epic = body["createEpic"]
        if not isinstance(epic, dict):
            raise Unreadable("createEpic is not an object")
        return _entries({"children": [], **epic, "title": epic.get("title")})
    if route != "tickets":
        return []
    words = ("title", "body", "description", "children", "epic")
    if body.get("retry") is not None and not any(body.get(key) for key in words):
        return []  # Sends no text of its own.
    return _entries(body)


def _route(url: str) -> tuple[str, bool]:
    """The ticket route ``url`` names, or "", and whether the shell could still make it one."""
    url = re.sub(r"\{[^{}]*\}", UNKNOWN, url)  # curl fills in {a,b} itself.
    scheme, mark, rest = url.partition("://")
    host, slash, path = (rest if mark else scheme).partition("/")
    path = unquote(re.split(r"[?#]", slash + path)[0])
    path = re.sub(r"\[[^\[\]]*\]", UNKNOWN, path)
    path = normpath(path) if path else ""
    if found := _ROUTE.search(path):
        return found.group(1), False
    whole = (UNKNOWN if UNKNOWN in host else "") + path
    if UNKNOWN not in whole:
        return "", False
    pattern = ".*".join(map(re.escape, whole.split(UNKNOWN)))
    ends = ("/api/agent/ticket", "/api/agent/tickets", "/api/agent/tickets/")
    return "", any(re.fullmatch(pattern, end) for end in ends)


def _sent(run: Run, name: str, value: str) -> str:
    """What one data option of ``curl`` sends."""
    if not value.startswith("@") or name == "--data-raw":
        return value
    return run.stdin_text() if value == "@-" else run.file(value[1:])


def _several(run: Run) -> bool:
    """Whether one ``curl`` makes separate requests: ``--next``, or ``-:`` for short."""
    for word in run.words:
        if word == "--next":
            return True
        if re.match(r"-[^-]", word):
            # The rest of a word is the value of the first option that takes one.
            flags = itertools.takewhile(lambda letter: letter not in _CURL_VALUES, word[1:])
            if ":" in flags:
                return True
    return False


def _hidden(run: Run, data: list[tuple[str, str]], config: bool) -> list[Filed]:
    """What ``curl`` files when only the shell knows its URL: nothing, unless its body could."""
    why = "its URL is built by the shell"
    split = _several(run) or any(name == "--json" for name, _ in data)
    if config or len(data) > 1 and split:
        raise Unreadable(why)
    # curl joins several values with "&". An encoded one is never JSON.
    raw = "&".join(_sent(run, n, v) if n != "--data-urlencode" else "=" for n, v in data)
    try:
        body = json.loads(raw)
    except ValueError:
        if raw.lstrip().startswith(("{", UNKNOWN)) and UNKNOWN in raw:
            raise Unreadable(f"{why}, and so is its body") from None
        return []  # The ticket routes take only JSON.
    if not isinstance(body, dict) or not any(body.get(word) for word in _TICKET_WORDS):
        return []
    try:
        return _request(raw, "tickets")
    except Unreadable as exc:
        raise Unreadable(
            f"{why} and its body can be a ticket, but {exc}. If it files none, write the URL out"
        ) from None


def _config_sends(run: Run, path: str) -> bool:
    """Whether a config file of ``curl`` has any option that is not known to be harmless."""
    try:
        text = run.file(path)
    except Unreadable as exc:
        raise Unreadable(f"its config file can add a request, and {exc}") from None
    lines = [line.strip() for line in text.split("\n")]
    return not all(_CURL_HARMLESS.match(line) for line in lines if line and line[0] != "#")


def _curl(run: Run) -> list[Filed]:
    """What one ``curl`` posts to a ticket route."""
    urls, data, method, unread, config = [], [], "", False, False
    configs = []
    args = iter(run.words[1:])
    for arg in args:
        if arg.startswith("--"):
            name, given, value = arg.partition("=")
            if name in ("--json", "--url", "--request") or name.startswith("--data"):
                value = value if given else next(args, "")
                if name == "--url":
                    urls.append(value)
                elif name == "--request":
                    method = value
                else:
                    data.append((name, value))
            elif name.startswith(("--form", "--config", "--upload-file", "--expand-")):
                unread, config = True, config or not name.startswith("--form")
                value = value if given else next(args, "")
                urls += [UNKNOWN] if name == "--expand-url" else []
                configs += [value] if name == "--config" else []
            elif not given and _CURL_LONG.fullmatch(name):
                next(args, "")
        elif arg.startswith("-") and len(arg) > 1:
            for at, letter in enumerate(arg[1:], 2):
                if letter in _CURL_VALUES:
                    value = arg[at:] or next(args, "")
                    if letter == "d":
                        data.append(("--data", value))
                    elif letter == "X":
                        method = value
                    unread = unread or letter in "FKT"
                    config = config or letter in "KT"
                    configs += [value] if letter == "K" else []
                    break
        else:
            urls.append(arg)
    later = configs and _several(run)
    if config and not urls or later or any(_config_sends(run, path) for path in configs):
        raise Unreadable("its URL or body is in a config file")
    found = [_route(url) for url in urls]
    routes = [route for route, _ in found if route]
    maybe = any(maybe for _, maybe in found)
    if not routes and not maybe:
        return []
    if not data and not unread and method.upper() in ("", "GET", "HEAD"):
        return []
    if not routes:
        return _hidden(run, data, config)
    if unread or len(data) != 1 or data[0][0] == "--data-urlencode":
        raise Unreadable("its body is not one JSON value")
    # curl sends the one body to every URL.
    if maybe and "tickets" not in routes:
        return _hidden(run, data, config)
    return _request(_sent(run, *data[0]), "tickets" if "tickets" in routes else "ticket")


_GQL = re.compile(
    r'\s*(?:(?P<note>#[^\n\r]*)|"""(?P<block>(?:\\"""|[\s\S])*?)"""|(?P<text>"(?:\\.|[^"\\\n])*")|\$(?P<var>\w+)'
    r"|(?P<mark>[{}\[\]():])|(?P<word>[^\s,{}\[\]():\"#]+)),?"
)


def _graphql(tokens: list[tuple[str, str]], names: dict) -> object:
    """The GraphQL value at the start of ``tokens``, with each variable filled in."""
    if not tokens:
        raise Unreadable("the mutation is not complete")
    kind, value = tokens.pop(0)
    if kind == "var":
        if value not in names:
            raise Unreadable(f"the variable ${value} has no value that can be read")
        return names[value]
    if kind == "block":
        return value.replace('\\"""', '"""')
    if kind == "text":
        return json.loads(value)
    if (kind, value) == ("mark", "["):
        items = []
        while tokens and tokens[0] != ("mark", "]"):
            items.append(_graphql(tokens, names))
        tokens[:1] = []
        return items
    if (kind, value) in (("mark", "{"), ("mark", "(")):
        fields = {}
        while tokens and tokens[0][1] not in ("}", ")"):
            key = tokens.pop(0)[1]
            if not tokens or tokens.pop(0) != ("mark", ":"):
                raise Unreadable("the mutation cannot be read")
            fields[key] = _graphql(tokens, names)
        tokens[:1] = []
        return fields
    return None  # A number, a name or true: never a title or a body.


def _linear_api(run: Run, words: list[str]) -> list[Filed]:
    query, names = "", {}
    args = iter(words)
    for arg in args:
        name, given, value = arg.partition("=")
        if name in ("--variable", "--variables-json"):
            value = value if given else next(args, "")
            if name == "--variable":
                key, _, word = value.partition("=")
                names[key] = run.file(word[1:]) if word.startswith("@") else _loaded(word)
            else:
                loaded = _loaded(value)
                if not isinstance(loaded, dict):
                    raise Unreadable("its variables are not JSON that can be read")
                names.update(loaded)
        elif not arg.startswith("-") and (not query or "{" in arg):
            query = arg
    query = query or run.stdin_text()
    # A comment or a string that names the mutation calls nothing.
    read = [
        (str(token.lastgroup), str(token.group(str(token.lastgroup))))
        for token in _GQL.finditer(query)
        if token.lastgroup != "note"
    ]
    calls = [
        at for at, (kind, word) in enumerate(read) if kind == "word" and _MUTATION.search(word)
    ]
    if UNKNOWN in query and not calls:
        raise Unreadable("its query is built by the shell")
    found = []
    for at in calls:
        tokens = read[at + 1 :]
        if tokens[:1] != [("mark", "(")]:
            continue  # The name of the operation, not the call.
        given = _graphql(tokens, names)
        given = _loaded(given.get("input", given)) if isinstance(given, dict) else given
        issues = given.get("issues", [given]) if isinstance(given, dict) else given
        if not isinstance(issues, list) or not issues:
            raise Unreadable("the mutation's issues cannot be read")
        for issue in issues:
            if not isinstance(issue, dict) or issue.get("descriptionData"):
                raise Unreadable("the mutation's title and description cannot be read")
            text = ticket_text(issue.get("title"), issue.get("description"))
            found.append((str(issue["title"]).strip(), text, ticket_id(issue.get("parentId"))))
    if calls and not found:
        raise Unreadable("the mutation cannot be read")
    return found


def _linear_create(run: Run, words: list[str]) -> list[Filed]:
    if {"-h", "--help"} & set(words):
        return []
    title = body = parent = None
    args = iter(words)
    for arg in args:
        name, given, value = arg.partition("=")
        if name in ("-t", "--title", "-d", "--description", "--description-file"):
            value = value if given else next(args, "")
            if name in ("-t", "--title"):
                title = value
            else:
                body = run.file(value) if name.endswith("-file") else value
        elif name in ("-p", "--parent"):
            parent = value if given else next(args, "")
        elif re.match(r"-p\S", arg):
            parent = arg[2:]
        elif re.match(r"-[td]\S", arg):
            title, body = (arg[2:], body) if arg[1] == "t" else (title, arg[2:])
    return [(str(title).strip(), ticket_text(title, body), ticket_id(parent))]


def filings(command: str, cwd: str) -> list[Filed]:
    """The name, text and parent of every ticket ``command`` files. Raises when one cannot be read."""
    found = []
    for run in runs(command, cwd):
        name, words = os.path.basename(run.words[0]), run.words[1:]
        if name == "curl":
            found += _curl(run)
        elif name == "linear":
            plain = [at for at, word in enumerate(words) if not word.startswith("-")]
            for at in plain[:2]:  # A global option may take a value before the subcommand.
                if words[at] in ("issue", "i") and words[at + 1 : at + 2] == ["create"]:
                    found += _linear_create(run, words[at + 2 :])
                    break
                if words[at] == "api":
                    found += _linear_api(run, words[at + 1 :])
                    break
        elif name in _SEND_CLIENTS:
            sends = any(re.match(r"--(?:post|body|method|raw)|POST$", word) for word in words)
            for route, maybe in map(_route, words):
                if route == "tickets" or route and "createEpic" in command or maybe and sends:
                    raise Unreadable(f"`{name}` is not read here: use `curl`")
        elif name in SHELLS | {"eval"}:
            raise Unreadable("it runs too many shells inside each other")
    texts = (_JOINED.sub("", unquote(script)) for script in scripts(command))
    if any(_SENDS.search(text) and _IN_SCRIPT.search(text) for text in texts):
        raise Unreadable("a script sends it: use `curl` or `linear issue create` directly")
    return found


# --- The gate -------------------------------------------------------------------
def _clause(text: str, key: str, size: int) -> str:
    """The part of ``text`` with this hash. State keeps no wording, so it is found again here."""
    text = _clean(text)
    starts = range(len(text) - size + 1) if size else ()
    return next((text[at : at + size] for at in starts if digest(text[at : at + size]) == key), "")


def _finding(row: list, text: str) -> str:
    relation, decision, key, size = row
    clause = _clause(text, key, size)
    ours = f'"{clause}"' if clause else "the text"
    if relation == "cites":
        return f"  - {ours} cites the agent record {decision} as a requirement. An agent wrote it."
    if relation == "unrequested":
        return f"  - {ours} is work that the owner's request {decision} does not ask for."
    return f"  - {ours} {relation} the decision {decision}."


def _refusal(action: str, open_texts: list[tuple[str, str, dict]], client: str) -> str:
    lines = [f"{action} is refused. Kory Source has no clean check of this exact text here:"]
    failed = False
    for name, text, check in open_texts:
        bad = check.get("verdict") == "failed"
        failed = failed or bad
        lines.append(f"- {name}: {'the check found a problem' if bad else 'not checked'}")
        lines += [_finding(row, text) for row in check.get("found", [])[:_FINDINGS]]
    if failed:
        lines.append(
            "Read each named decision. Fix the text and check it again, or ask the owner one "
            "question that names both sides. That question must not offer `Create EPIC`."
        )
    if len(open_texts) > sum(c.get("verdict") == "failed" for _, _, c in open_texts):
        lines += [HOW_TO_CHECK, NO_PICK if client == "kory" else HOW_TO_ASK]
        if client not in ("claude", "kory"):
            lines.append(
                "If the owner already picked and this still refuses, this CLI did not give the "
                "answer to the hook. File it from Claude Code."
            )
    return "\n".join(lines)


def _open_texts(payload: Payload, texts: list, picks: bool, plan: bool = True) -> list:
    """The texts that may not go on, each with its last check as a plan or as a ticket."""
    if not payload.session:
        return [(row[0], row[1], {}) for row in texts]
    with _open(payload.session) as session:
        checks, picked = session.get("checks", {}), session.get("picked", [])
    found = []
    for name, text, *parent in texts:
        forms = _forms(text) if plan else [text]  # A ticket's title is part of its text.
        known = _about(checks, forms, "plan" if plan else "ticket", *parent)
        bad = next((check for check in known if check.get("verdict") == "failed"), None)
        if bad is None and any(check.get("verdict") == "clean" for check in known):
            continue
        if bad is None and picks and any(digest(form) in picked for form in forms):
            continue
        found.append((name, text, bad or {}))
    return found


def _check_questions(payload: Payload) -> str | None:
    asked = questions(payload)
    offering = [question for question in asked if question.offers(_OFFER)]
    showing = [q for q in asked if q.shown or q.offers(_FILE)]
    if not offering and not showing:
        return None
    if _get(payload.input, "answers"):
        return "Only the owner answers this question. Ask it with no `answers` in it."
    action = "This `Create EPIC` offer" if offering else "This question"
    if showing:
        if payload.client == "kory":
            return f"{action} is refused. {NO_PICK}"
        shown = [block for question in showing for block in question.shown]
        if bad := [row for row in _open_texts(payload, shown, False) if row[2]]:
            return _refusal(action, bad, payload.client)
        if not all(
            q.pick_is_deliberate and q.shown and all(text for _, text in q.shown) for q in showing
        ):
            return f"{action} is refused. {HOW_TO_ASK}"
    for question in offering:
        if reason := _check_offer(payload, question, action, len(offering) == 1):
            return reason
    return None


def _check_offer(payload: Payload, question: Question, action: str, only: bool) -> str | None:
    """Each offer needs a checked plan of its own."""
    try:
        plans = _plans(payload, question, only)
    except Unreadable as exc:
        return f"{action} is refused: {exc}."
    shown = question.shown
    if not plans and not any(name.casefold() == "plan" for name, _ in shown):
        return (
            f"{action} is refused, because the hook cannot find the plan it is about. Put the plan "
            "in a Markdown file and name the file's full path in the question, or put the plan in "
            f"the question under the heading `## Plan to approve`. {HOW_TO_CHECK}"
            + (f" {HOW_TO_ASK}" if question.hidden else "")
        )
    keys = {digest(text) for _, text in shown}
    plans = [row for row in plans if not keys & set(map(digest, _forms(row[1])))]
    if left := _open_texts(payload, plans, True):
        return _refusal(action, left, payload.client)
    return None


def refuse(payload: Payload, cwd: str) -> str | None:
    """Why this offer or filing must not go on, or None."""
    command = payload.command
    if command is None:
        return _check_questions(payload)
    try:
        texts = filings(command, payload.command_cwd or cwd)
    except Unreadable as exc:
        return (
            f"This ticket filing is refused, because its text cannot be read: {exc}. Write the "
            "request to a file first, and its URL in full. Then send that file in a command of its own, with "
            "`curl -d @<file>` or `linear issue create --title <title> --description-file <file>`. "
            f"{HOW_TO_CHECK}"
        )
    if left := _open_texts(payload, texts, True, plan=False):
        rows = [(f"ticket {name!r}", text, check) for name, text, check in left]
        reason = _refusal("This ticket filing", rows, payload.client)
        if "curl" in command and re.search(r"[$`]", command):
            reason += "\nIf the request files no ticket, write the URL out in full."
        return reason
    return None

"""Classify the Kory Source review of one pull-request head.

The auto-review path posts COMMENT reviews as the GitHub App
``kory-source[bot]``. The review body and every inline comment start with the
preamble from ``review_preamble``:

    **Kory Source (secondary reviewer)**

    Reviewed head `<full sha>`
    Role: gate

Kory does not edit that review in place. A later head gets a new review.
"Landed for this head" means that line names the exact full sha. ``line``
may be null on a live inline comment, so the sha line is the freshness test.

The Kory gate is the primary merge bar. ``KORY_SOURCE_MERGE_GATE`` is on
when it is unset, empty, ``1``, ``true``, ``yes``, or ``on``. It is off only
for ``0``, ``false``, ``no``, or ``off``. Any other value is on, so a typo
fails closed to the primary bar. ``--gate-warning`` names that value.

A body whose ``Role:`` line is ``gate`` counts. A ``Role: incomplete``
review never makes the gate present, but its Blockers count and wake the
waiter until a later gate review of that head. An opinion review, and a
review with no role line, do not satisfy the wait and their blockers do not
count, with one exception. A Kory review of the exact head, of any role,
whose body rates it ``Confidence: 5/5`` is final for that head when no Kory
comment on that head carries a real Blocker. It makes the gate present and
the wait done, so the ship does not wait for a ``Role: gate`` review. A
lower rating, a Blocker, or a review of another head keeps the wait. ``KORY_SOURCE_MERGE_GATE`` off does not clear those counts and does
not end the wait. Only the ship waiter can waive a missing review during a
confirmed outage.

When the gate review of the head is present, it is the bar. After 30 minutes
without it, the waiter reports that the gate is missing unless the ship
qualifies for the confirmed outage waiver.

Severity badges live on the inline comments (``providers/formatting.py``).
A gate Blocker blocks the ship. A decision row lives in the Decisions
section. Findings stay empty. It is not a review comment and it is not a
Blocker. An older comment titled ``Contradicts a human decision``,
``Extrapolates without a human approval``, or ``Contradicts what a human
said``, or a body that contains ``FYI — for the author``, is the same kind
of row, including when an older badge line is also present. That title is
a whole line, or the bold title after the badge. A finding whose line opens
with ``HUMAN ATTENTION:`` is the same kind of row: the coding agent applies
the owner's recorded rules, fixes what it can, and lists the rest. It does not increment
``kory_blockers`` or ``kory_warnings``, does not set ``kory_wake``, and
does not update ``kory_ack``. A real Warning is reported. Suggestion and
nitpick do not gate.
This module does not decide the fix cycle. The ship skills do.

``kory_source_review.py`` identifies these rows so an other-author count
can drop them. That filter is not this gate.
"""

from __future__ import annotations

import json
import os
import re
import sys
from collections.abc import Iterator
from datetime import datetime, timedelta, timezone
from pathlib import Path

from kory_source_review import is_kory_source_app

HEAD_WAIT = timedelta(minutes=30)
_ANSI = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
_HEAD_LINE = re.compile(r"Reviewed head `([0-9a-f]{40})`")
_ROLE_LINE = re.compile(r"(?m)^Role: ([a-z]+)\s*$")
# The rating line of a posted review, or the bare line. Not a rating inside a sentence.
_CONFIDENCE = re.compile(r"^(<summary><b>)?Confidence: ([0-5])/5(?(1)</b> .*|\s*)$")
_TIME = re.compile(r"(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})")
_FENCE = re.compile(r"^ {0,3}(`{3,}(?=[^`]*$)|~{3,})(.*)$")
_GATE_ON = {"", "1", "true", "yes", "on"}
_GATE_OFF = {"0", "false", "no", "off"}

_BLOCKER = "\U0001f6d1"
_WARNING = "\u26a0"
_SUGGESTION = "\U0001f4a1"
_NITPICK = "\U0001f4ac"


def parse_time(value: object) -> datetime | None:
    """UTC timestamp at one-second resolution. Unparseable values are None."""
    if value is None:
        return None
    match = _TIME.match(str(value).strip())
    if not match:
        return None
    # Stock macOS has Python 3.9, so this stays timezone.utc (datetime.UTC is 3.11+).
    return datetime.strptime(match.group(1), "%Y-%m-%dT%H:%M:%S").replace(tzinfo=timezone.utc)  # noqa: UP017


def merge_gate_enabled() -> bool:
    """True unless ``KORY_SOURCE_MERGE_GATE`` is an explicit off value."""
    return os.environ.get("KORY_SOURCE_MERGE_GATE", "").strip().lower() not in _GATE_OFF


def gate_warning() -> str:
    """One line naming an unrecognized switch value, or empty."""
    raw = os.environ.get("KORY_SOURCE_MERGE_GATE", "")
    value = raw.strip().lower()
    if value in _GATE_ON or value in _GATE_OFF:
        return ""
    return f"KORY_SOURCE_MERGE_GATE={raw!r} is not a recognized value; the Kory merge gate stays on"


def head_sha_of(body: object) -> str:
    """The full sha named by the preamble, or empty when the line is absent."""
    match = _HEAD_LINE.search(str(body or ""))
    return match.group(1) if match else ""


def role_of(body: object) -> str:
    """The preamble role, or empty when the line is absent."""
    match = _ROLE_LINE.search(str(body or ""))
    return match.group(1) if match else ""


_DECISION_TITLES = (
    "Contradicts a human decision",
    "Extrapolates without a human approval",
    "Contradicts what a human said",
    "FYI — for the author",
    "FYI - for the author",
)


def _unfenced_lines(body: object) -> Iterator[str]:
    """The lines outside code samples, so quoted code never clears a finding.

    Fences follow CommonMark: a run of 3+ backticks or tildes opens one, and
    only a bare run of the same character, at least as long, closes it. A
    language-tagged fence line inside a sample does not close the sample.
    """
    fence = ""
    for line in str(body or "").splitlines():
        match = _FENCE.match(line)
        if fence:
            if match and match[1].startswith(fence) and not match[2].strip():
                fence = ""
        elif match:
            fence = match[1]
        else:
            yield line


def confidence_of(body: object) -> int | None:
    """The ``Confidence: N/5`` rating line of a review body, or None. The lowest one counts."""
    found = (_CONFIDENCE.match(line) for line in _unfenced_lines(body))
    return min((int(match[2]) for match in found if match), default=None)


def _decision_line(line: str) -> bool:
    """True when this line is a decision-row title or the FYI marker."""
    text = line.strip()
    if text.startswith("**") and text.endswith("**") and len(text) > 4:
        text = text[2:-2].strip()
    return text in _DECISION_TITLES


def _human_attention_line(line: str) -> bool:
    """True when this unindented line opens a ``HUMAN ATTENTION:`` explanation.

    One leading ``**`` pair is allowed. An indented line or a bullet is not.
    """
    text = line.rstrip()
    if text.startswith("**"):
        text = text[2:]
    return text.startswith("HUMAN ATTENTION:")


def _is_decision_fyi(body: object) -> bool:
    """A decision comment is an FYI even when an older gate still prints a badge.

    The title has to be its own line. A sentence or a code sample that merely
    quotes the title stays a real finding.
    """
    return any(_decision_line(line) for line in _unfenced_lines(body))


def _is_human_attention(body: object) -> bool:
    """A gate finding whose line opens with ``HUMAN ATTENTION:`` never blocks.

    The opening has to start its own line. A sentence that merely quotes it
    stays a real finding. Opinion dispositions still list it.
    """
    return any(_human_attention_line(line) for line in _unfenced_lines(body))


def severity_of(body: object) -> str:
    """The first severity badge line, or empty when the comment has none.

    The badge is its own line and starts with the formatter emoji. Later
    prose that says "warning" is not a badge.
    """
    for raw in str(body or "").splitlines():
        line = raw.strip()
        if line.startswith(_BLOCKER):
            return "blocker"
        if line.startswith(_WARNING):
            return "warning"
        if line.startswith(_SUGGESTION):
            return "suggestion"
        if line.startswith(_NITPICK):
            return "nitpick"
    return ""


def _take(doc: object, items: list) -> None:
    if isinstance(doc, list) and doc and all(isinstance(item, list) for item in doc):
        for page in doc:
            _take(page, items)
        return
    if isinstance(doc, list) and all(isinstance(item, dict) for item in doc):
        items.extend(doc)
        return
    if isinstance(doc, dict) and "message" in doc and "user" not in doc and "id" not in doc:
        raise ValueError("error-body")
    if isinstance(doc, dict) and "sha" in doc and "commit" in doc:
        return
    if isinstance(doc, dict) and ("user" in doc or "body" in doc or "id" in doc):
        items.append(doc)
        return
    raise ValueError("shape")


def load_pages(raw: str) -> tuple[list | None, bool]:
    """Comment or review pages, and whether the body was complete.

    ``gh api --paginate`` prints one JSON array per page, back to back.
    ``--slurp`` wraps those pages in one array. An empty body, an error
    object, or a truncated first page is unreadable (``None``, incomplete).
    A later page that fails to parse keeps the pages already read and
    reports incomplete. The waiter and the Kory gate share this parser.
    """
    text = _ANSI.sub("", raw)
    if not text.strip():
        return None, False
    decoder = json.JSONDecoder(strict=False)
    docs: list = []
    index = 0
    truncated = False
    try:
        while index < len(text):
            while index < len(text) and text[index].isspace():
                index += 1
            if index >= len(text):
                break
            doc, index = decoder.raw_decode(text, index)
            docs.append(doc)
    except json.JSONDecodeError:
        if not docs:
            return None, False
        truncated = True
    items: list = []
    try:
        for doc in docs:
            _take(doc, items)
    except ValueError:
        if not items:
            return None, False
        return items, False
    return items, not truncated


def load_items(raw: str) -> list | None:
    """The pages from ``load_pages``, without the completeness flag."""
    items, _complete = load_pages(raw)
    return items


def commit_time(raw: str) -> datetime | None:
    """Committer date, then author date. None when the body is not a commit."""
    text = _ANSI.sub("", raw)
    if not text.strip():
        return None
    try:
        doc = json.JSONDecoder(strict=False).decode(text)
    except json.JSONDecodeError:
        return None
    commit = doc.get("commit") if isinstance(doc, dict) else None
    if not isinstance(commit, dict):
        return None
    for who in ("committer", "author"):
        person = commit.get(who) or {}
        if isinstance(person, dict):
            stamp = parse_time(person.get("date"))
            if stamp is not None:
                return stamp
    return None


def _of_this_head(item: dict, sha: str, role: str = "gate") -> bool:
    if not (is_kory_source_app(item) and head_sha_of(item.get("body")) == sha):
        return False
    # Only Role: gate counts. The off switch does not accept another role.
    return role_of(item.get("body")) == role


def _incomplete_blockers(reviews: list, comments: list, sha: str) -> list[dict]:
    """Blockers of a ``Role: incomplete`` review of this head that no later gate review replaced.

    That review is a gate review that could not finish. It never makes the gate present.
    """
    gates = [item for item in reviews if isinstance(item, dict) and _of_this_head(item, sha)]
    times = [parse_time(item.get("submitted_at")) for item in gates]
    judged = max((time for time in times if time is not None), default=None)
    found = []
    for item in comments:
        if not (isinstance(item, dict) and _of_this_head(item, sha, "incomplete")):
            continue
        created = parse_time(item.get("created_at"))
        later = judged is not None and created is not None and created > judged
        if _real_blocker(item.get("body")) and (later or not gates):
            found.append(item)
    return found


def _real_blocker(body: object) -> bool:
    """A Blocker badge that is not a decision row or a HUMAN ATTENTION line."""
    return severity_of(body) == "blocker" and not (
        _is_decision_fyi(body) or _is_human_attention(body)
    )


def _outage_blockers(reviews: list, comments: list, sha: str) -> list[dict]:
    """Find head Blockers from any Kory review or inline comment."""
    head_reviews = [
        item for item in reviews if isinstance(item, dict) and head_sha_of(item.get("body")) == sha
    ]
    # GitHub can move an inline comment to a newer commit as the diff changes.
    # Prefer its reviewed-head marker, then the original commit when available.
    head_comments = [
        item
        for item in comments
        if isinstance(item, dict)
        and (
            head_sha_of(item.get("body")) or item.get("original_commit_id") or item.get("commit_id")
        )
        == sha
    ]
    return [
        {"severity": "blocker", "where": _where(item), "title": _title(item.get("body"))}
        for item in head_reviews + head_comments
        if is_kory_source_app(item) and _real_blocker(item.get("body"))
    ]


def _final_five(reviews: list, comments: list, sha: str) -> bool:
    """A 5/5 Kory review of this exact head, any role, with no Blocker on the head.

    Any Kory Blocker on this head, from any role, keeps the wait. That is
    stricter than linking comments to their review, which a missing
    ``pull_request_review_id`` would defeat.
    """
    rated = [
        item
        for item in reviews
        if isinstance(item, dict)
        and is_kory_source_app(item)
        and head_sha_of(item.get("body")) == sha
        and confidence_of(item.get("body")) == 5
    ]
    if not rated or any(_real_blocker(item.get("body")) for item in rated):
        return False
    return not any(
        isinstance(item, dict)
        and is_kory_source_app(item)
        and head_sha_of(item.get("body")) == sha
        and _real_blocker(item.get("body"))
        for item in comments
    )


def _apply_gate_switch(result: dict) -> dict:
    """The off switch does not clear the gate.

    No other reviewer is a fallback. An explicit off value still leaves the
    ``kory_gate`` token at 0 so the warning stays visible. Counts, the wait,
    and findings stay as classified.
    """
    return result


def _title(body: object) -> str:
    severity_seen = False
    for raw in str(body or "").splitlines():
        line = raw.strip()
        if not severity_seen:
            if severity_of(line):
                severity_seen = True
            continue
        if line.startswith("**") and line.endswith("**") and len(line) > 4:
            return line[2:-2].strip()
    return ""


def _where(item: dict) -> str:
    path = str(item.get("path") or "")
    line = item.get("line")
    if line is None:
        line = item.get("original_line")
    if path and line is not None:
        return f"{path}:{line}"
    return path


def classify(
    reviews: list | None,
    comments: list | None,
    sha: str,
    head_time: datetime | None,
    now: datetime,
    since: datetime | None = None,
) -> dict:
    """One head's Kory gate.

    ``kory_head`` is ``present`` when a Kory review or inline comment of
    role ``gate`` names this exact sha, or when a Kory review of any role
    rates this exact sha ``Confidence: 5/5`` with no Blocker on it. ``kory_wait`` is ``done`` when that
    review is present, or when it is absent and the head commit is at least
    30 minutes old. A missing clock or an unreadable list stays ``open``.
    ``kory_wake`` is 1 when a gate Blocker names this sha, or a gate Warning
    on this sha is newer than ``since``. A Blocker of an ``incomplete`` review
    counts and wakes too, until a later gate review of this sha. A decision-row title does not wake
    and does not count as a Blocker or a Warning. An opinion review does
    not count.
    The merge-gate switch does not change this result.
    """
    unreadable = {
        "kory_head": "unreadable",
        "kory_blockers": 0,
        "kory_warnings": 0,
        "kory_wake": 0,
        "kory_wait": "open",
        "kory_ack": "",
        "findings": [],
    }
    if reviews is None and comments is None or not sha:
        return _apply_gate_switch(unreadable)
    if reviews is None or comments is None:
        # One list is unreadable. A Blocker in the other one still counts.
        read = classify(reviews or [], comments or [], sha, head_time, now, since)
        return apply_incomplete(read)

    review_hit = any(_of_this_head(item, sha) for item in reviews if isinstance(item, dict))
    own = [item for item in comments if isinstance(item, dict) and _of_this_head(item, sha)]
    unfinished = _incomplete_blockers(reviews, comments, sha)
    findings = []
    blockers = 0
    warnings = 0
    wake = 0
    ack_at = None
    for item in own + unfinished:
        kind = severity_of(item.get("body"))
        if kind in {"blocker", "warning"} and (
            _is_decision_fyi(item.get("body")) or _is_human_attention(item.get("body"))
        ):
            kind = "fyi"
        created = parse_time(item.get("created_at"))
        if kind == "fyi":
            findings.append(
                {
                    "severity": kind,
                    "where": _where(item),
                    "title": _title(item.get("body")),
                }
            )
            continue
        if kind == "blocker":
            blockers += 1
            wake = 1
        elif kind == "warning":
            warnings += 1
            if since is None or (created is not None and created > since):
                wake = 1
        elif kind not in {"suggestion", "nitpick"}:
            continue
        else:
            created = None
        if created is not None and (ack_at is None or created > ack_at):
            ack_at = created
        findings.append(
            {
                "severity": kind,
                "where": _where(item),
                "title": _title(item.get("body")),
            }
        )

    present = review_hit or bool(own) or _final_five(reviews, comments, sha)
    wait = "done" if present or head_time is not None and now - head_time >= HEAD_WAIT else "open"
    return _apply_gate_switch(
        {
            "kory_head": "present" if present else "absent",
            "kory_blockers": blockers,
            "kory_warnings": warnings,
            "kory_wake": wake,
            "kory_wait": wait,
            "kory_ack": ack_at.strftime("%Y-%m-%dT%H:%M:%SZ") if ack_at else "",
            "findings": findings,
        }
    )


def apply_incomplete(result: dict) -> dict:
    """A failed page fetch must not look like a finished read.

    A parsed Blocker stays visible and the wait stays open. Any other
    incomplete read is unreadable, including one that parsed a Warning and
    missed a later Blocker. That Warning count and its findings stay.
    A read with no Blocker and no Warning drops its findings. The merge-gate
    switch does not turn an incomplete read into a clean one.
    """
    out = dict(result)
    out["kory_wait"] = "open"
    if out["kory_head"] == "absent":
        out["kory_head"] = "unreadable"  # A gate review may be in the part that was not read.
    if out["kory_blockers"] == 0:
        out["kory_head"] = "unreadable"
        out["kory_wake"] = 0
        if out["kory_warnings"] == 0:
            out["kory_ack"] = ""
            out["findings"] = []
    return out


def format_tokens(result: dict) -> str:
    gate_bit = "1" if merge_gate_enabled() else "0"
    line = (
        f"kory_head={result['kory_head']} "
        f"kory_blockers={result['kory_blockers']} "
        f"kory_warnings={result['kory_warnings']} "
        f"kory_wake={result['kory_wake']} "
        f"kory_wait={result['kory_wait']} "
        f"kory_gate={gate_bit}"
    )
    ack = result.get("kory_ack") or ""
    if ack:
        line += f" kory_ack={ack}"
    return line


def format_report(result: dict) -> str:
    lines = [format_tokens(result)]
    for finding in result["findings"]:
        title = finding["title"] or "(no title)"
        where = finding["where"] or "(no path)"
        lines.append(f"{finding['severity']} {where} {title}")
    return "\n".join(lines) + "\n"


# Anyone can comment on a public pull request. GitHub names the author's role in each comment.
_MAY_ANSWER = {"OWNER", "MEMBER", "COLLABORATOR"}
DISPOSITION_OPEN = re.compile(r"<!-- kory-opinion-dispositions head=([0-9a-f]{40}) -->")
DISPOSITION_CLOSE = "<!-- /kory-opinion-dispositions -->"
# The location is ``path:line``, ``path`` alone when the finding has no line,
# or ``(no path)`` when it has neither.
DISPOSITION_LINE = re.compile(r"^- (Fixed|Declined|Deferred) `([^`\s]+|\(no path\))`: (\S.*)$")


def opinion_findings(reviews: list | None, comments: list | None, sha: str) -> list | None:
    """Blockers and Warnings of the newest ``Role: opinion`` review of this sha.

    These never gate. ``ship-pr`` lists them so the thread can write one
    disposition line for each before the merge. Decision rows are FYI and
    are skipped. Suggestions and nitpicks are skipped. No opinion review of
    this sha is an empty list. An unreadable read is None.
    """
    if reviews is None or comments is None or not sha:
        return None
    ids = [
        item.get("id")
        for item in reviews
        if isinstance(item, dict)
        and is_kory_source_app(item)
        and head_sha_of(item.get("body")) == sha
        and role_of(item.get("body")) == "opinion"
        and isinstance(item.get("id"), int)
    ]
    if not ids:
        return []
    newest = max(ids)
    found = []
    for item in comments:
        if not isinstance(item, dict) or item.get("pull_request_review_id") != newest:
            continue
        body = item.get("body")
        kind = severity_of(body)
        if kind not in {"blocker", "warning"} or _is_decision_fyi(body):
            continue
        found.append({"severity": kind, "where": _where(item), "title": _title(body)})
    return found


def format_opinion(found: list | None) -> str:
    if found is None:
        return "opinion_findings=unreadable\n"
    lines = [f"opinion_findings={len(found)}"]
    for finding in found:
        lines.append(
            f"{finding['severity']} {finding['where'] or '(no path)'} {finding['title'] or '(no title)'}"
        )
    return "\n".join(lines) + "\n"


def parse_dispositions(text: str) -> list[dict]:
    """Disposition lines from every marked block in a comment body."""
    rows: list[dict] = []
    head = ""
    for raw in str(text or "").splitlines():
        line = raw.strip()
        opened = DISPOSITION_OPEN.search(line)
        if opened:
            head = opened.group(1)
            continue
        if line == DISPOSITION_CLOSE:
            head = ""
            continue
        match = DISPOSITION_LINE.match(line)
        if head and match:
            rows.append(
                {
                    "head": head,
                    "outcome": match.group(1),
                    "where": match.group(2),
                    "note": match.group(3),
                }
            )
    return rows


def answered(issue_comments: list, sha: str) -> list[dict]:
    """Disposition rows for this head in PR-level comments of people who work on the repository."""
    rows: list[dict] = []
    for item in issue_comments:
        if isinstance(item, dict) and item.get("author_association") in _MAY_ANSWER:
            rows.extend(row for row in parse_dispositions(item.get("body")) if row["head"] == sha)
    return rows


def is_answered(finding: dict, rows: list[dict]) -> bool:
    """A row answers a finding when the location matches and the note quotes its whole title.

    The note starts with the title in backticks. The closing backtick ends the
    note, or is followed by ``.``, alone or then a space. The quote marks where
    the title ends, so a title with a period, or one ending in ``.``, ``?`` or
    ``!``, still matches only itself. A finding with no title or no path is
    answered as ``(no title)`` or ``(no path)``, the placeholders
    ``format_opinion`` prints. Two findings on one ``path:line`` need two rows.
    """
    where = finding["where"] or "(no path)"
    quoted = f"`{finding['title'] or '(no title)'}`"
    for row in rows:
        if row["where"] != where or not row["note"].startswith(quoted):
            continue
        rest = row["note"][len(quoted) :]
        if rest in ("", ".") or rest.startswith(". "):
            return True
    return False


def classify_files(
    sha: str,
    reviews_path: Path,
    comments_path: Path,
    commit_path: Path,
    since_raw: str = "",
    now: datetime | None = None,
    *,
    outage: bool = False,
) -> dict:
    reviews, reviews_complete = load_pages(
        reviews_path.read_text(encoding="utf-8", errors="replace")
    )
    comments, comments_complete = load_pages(
        comments_path.read_text(encoding="utf-8", errors="replace")
    )
    head_time = commit_time(commit_path.read_text(encoding="utf-8", errors="replace"))
    since = parse_time(since_raw) if since_raw else None
    result = classify(reviews, comments, sha, head_time, now or datetime.now(timezone.utc), since)  # noqa: UP017
    if outage:
        seen = {
            (item["where"], item["title"])
            for item in result["findings"]
            if item["severity"] == "blocker"
        }
        for blocker in _outage_blockers(reviews or [], comments or [], sha):
            key = blocker["where"], blocker["title"]
            if key in seen:
                continue
            seen.add(key)
            result["findings"].append(blocker)
            result["kory_blockers"] += 1
            result["kory_wake"] = 1
    return result if reviews_complete and comments_complete else apply_incomplete(result)


def main(argv: list[str]) -> int:
    if argv == ["--gate-enabled"]:
        return 0 if merge_gate_enabled() else 1
    if argv == ["--gate-warning"]:
        warning = gate_warning()
        if warning:
            print(warning)
        return 0
    if argv[:1] == ["--opinion"] and len(argv) == 5:
        sha = argv[1]
        reads = [
            load_pages(Path(path).read_text(encoding="utf-8", errors="replace"))
            for path in argv[2:]
        ]
        if not all(complete for _items, complete in reads):
            # A partial read must not look like "nothing to answer".
            sys.stdout.write(format_opinion(None))
            return 0
        (reviews, _), (comments, _), (issue_comments, _) = reads
        found = opinion_findings(reviews, comments, sha)
        done = answered(issue_comments, sha)
        sys.stdout.write(format_opinion([item for item in found if not is_answered(item, done)]))
        return 0
    report = False
    incomplete = False
    outage = False
    args: list[str] = []
    for arg in argv:
        if arg == "--report":
            report = True
        elif arg == "--incomplete":
            incomplete = True
        elif arg == "--outage":
            outage = True
        else:
            args.append(arg)
    if len(args) not in {4, 5}:
        print(
            "usage: kory_head_review.py [--report] [--incomplete] [--outage] "
            "<sha> <reviews.json> <comments.json> <commit.json> [since]\n"
            "       kory_head_review.py --opinion <sha> <reviews.json> <comments.json> <issue_comments.json>\n"
            "       kory_head_review.py --gate-enabled\n"
            "       kory_head_review.py --gate-warning",
            file=sys.stderr,
        )
        return 2
    sha, reviews, comments, commit = args[:4]
    since = args[4] if len(args) == 5 else ""
    result = classify_files(sha, Path(reviews), Path(comments), Path(commit), since, outage=outage)
    if incomplete:
        result = apply_incomplete(result)
    sys.stdout.write(format_report(result) if report else format_tokens(result) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))

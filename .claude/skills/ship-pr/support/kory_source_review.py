"""Identify Kory Source secondary reviews so an other-author count can drop them.

This filter is not the ship gate. Blockers and Warnings on the review of the
final head are classified by ``kory_head_review.py``. A login that is not
Kory Source stays in the list, including one that quotes the label.

The GitHub App posts as ``kory-source[bot]`` (slug ``kory-source``). A review
body is labelled ``Kory Source (secondary reviewer)``. Inline comments from
that app may omit the label, so the login is the primary key. A different bot
login that carries the label is still Kory Source. A person who quotes the
label is not.
"""

from __future__ import annotations

import json
import re
import sys

LABEL = "Kory Source (secondary reviewer)"
_LOGIN = re.compile(r"^kory-source(?:\[bot\])?$", re.IGNORECASE)


def is_kory_source_review(comment: object) -> bool:
    """True when this GitHub comment or review is a Kory Source secondary review."""
    if not isinstance(comment, dict):
        return False
    user = comment.get("user") or {}
    if not isinstance(user, dict):
        user = {}
    login = str(user.get("login") or "")
    if "greptile" in login.lower():
        return False
    if _LOGIN.fullmatch(login):
        return True
    body = str(comment.get("body") or "")
    if LABEL not in body:
        return False
    if str(user.get("type") or "").lower() == "bot":
        return True
    return login.lower().endswith("[bot]")


def omit_kory_source_reviews(doc: object) -> object:
    """Drop Kory Source rows from a comment list or a slurped page list.

    ``gh api`` prints one JSON array. ``gh api --paginate --slurp`` prints an
    array of those pages. Anything else is returned unchanged so a non-comment
    payload is not rewritten.
    """
    if isinstance(doc, list):
        if doc and all(isinstance(item, dict) for item in doc):
            return [item for item in doc if not is_kory_source_review(item)]
        return [omit_kory_source_reviews(item) for item in doc]
    return doc


def main() -> None:
    raw = sys.stdin.read()
    if not raw.strip():
        sys.stdout.write(raw)
        return
    doc = json.loads(raw)
    json.dump(omit_kory_source_reviews(doc), sys.stdout)
    sys.stdout.write("\n")


if __name__ == "__main__":
    main()

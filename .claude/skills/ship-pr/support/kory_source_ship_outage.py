"""Confirm a Kory Source outage for the ship waiter.

An outage is a service that is down (``probe``), or reviews that have stalled
(``stalled <owner/repo>``): no pull request of the repository gets the review a
ship needs, whatever the health check says.

This copy serves a checkout with no Kory Code install. ``KORY_SOURCE_URL``
names the Kory Source service, such as ``https://kory-source.example.com``.
Without it ``probe`` cannot confirm that the service is down. ``stalled`` reads
only GitHub and does not need it. A Kory Code session uses the helper of its own
install, which also reads the ship authorization.
"""

import json
import os
import socket
import subprocess
import sys
import time
from contextlib import closing
from datetime import datetime, timedelta, timezone
from http.client import HTTPException, HTTPSConnection
from urllib.parse import urlsplit

from kory_head_review import (
    _ANSI,
    HEAD_WAIT,
    confidence_of,
    head_sha_of,
    parse_time,
    role_of,
)
from kory_source_review import is_kory_source_review

STALL_QUIET = timedelta(minutes=60)
STALL_HEADS = 3
# An older head is likely abandoned. It is not evidence that reviews stopped.
STALL_HEAD_LIMIT = timedelta(hours=12)
STALL_QUERY = """query($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    pullRequests(first: 60, orderBy: {field: UPDATED_AT, direction: DESC}) {
      pageInfo { hasNextPage }
      nodes {
        state createdAt updatedAt headRefOid
        commits(last: 1) { nodes { commit { committedDate } } }
        reviews(last: 20) {
          pageInfo { hasPreviousPage }
          nodes { body submittedAt user: author { login type: __typename } }
        }
      }
    }
  }
}"""


def service_down() -> bool:
    """One health request. Only a refused or lost connection, a timeout or HTTP 5xx is down."""
    try:
        url = urlsplit(os.environ.get("KORY_SOURCE_URL", "").strip())
        host, port = url.hostname, url.port
    except ValueError:
        return False
    if url.scheme != "https" or not host:
        return False
    try:
        with closing(HTTPSConnection(host, port, timeout=5)) as connection:
            connection.request("GET", url.path.rstrip("/") + "/health")
            return 500 <= connection.getresponse().status <= 599
    except (ConnectionError, socket.timeout):  # noqa: UP041 — not TimeoutError on Python 3.9
        return True
    except (HTTPException, OSError):
        # DNS, TLS and protocol errors do not establish an outage.
        return False


def confirmed_down() -> bool:
    if not service_down():
        return False
    time.sleep(2)
    return service_down()


def _qualifies(review: dict) -> bool:
    """A review that can meet the ship bar: ``Role: gate``, or any role at 5/5."""
    return is_kory_source_review(review) and (
        role_of(review["body"]) == "gate" or confidence_of(review["body"]) == 5
    )


def is_stalled(page: dict, now: datetime) -> bool:
    """No qualifying review on any pull request lately, while several heads wait.

    A list that is cut off before the quiet period starts proves nothing.
    Malformed data raises, and the caller reads that as no stall.
    """
    pulls = page["nodes"]
    quiet_since = now - STALL_QUIET
    if page["pageInfo"]["hasNextPage"] and parse_time(pulls[-1]["updatedAt"]) > quiet_since:
        return False
    waiting = 0
    for pull in pulls:
        reviews = pull["reviews"]["nodes"]
        cut_off = pull["reviews"]["pageInfo"]["hasPreviousPage"]
        if cut_off and parse_time(reviews[0]["submittedAt"]) > quiet_since:
            return False
        qualifying = [review for review in reviews if _qualifies(review)]
        if any(parse_time(review["submittedAt"]) > quiet_since for review in qualifying):
            return False
        committed = parse_time(pull["commits"]["nodes"][0]["commit"]["committedDate"])
        waited = now - max(committed, parse_time(pull["createdAt"]))
        reviewed = any(head_sha_of(review["body"]) == pull["headRefOid"] for review in qualifying)
        if (
            pull["state"] == "OPEN"
            and waited >= HEAD_WAIT
            and now - committed <= STALL_HEAD_LIMIT
            and not reviewed
            and not cut_off  # An earlier review could cover this head.
        ):
            waiting += 1
    return waiting >= STALL_HEADS


def reviews_stalled(repo: str) -> bool:
    """Missing, partial or malformed GitHub data never proves a stall."""
    try:
        owner, name = repo.split("/")
        read = subprocess.run(
            ["gh", "api", "graphql"]
            + ["-f", f"query={STALL_QUERY}", "-f", f"owner={owner}", "-f", f"name={name}"],
            capture_output=True,
            encoding="utf-8",
            timeout=30,
            check=True,
        )
        answer = json.loads(_ANSI.sub("", read.stdout))
        if "errors" in answer:
            return False
        page = answer["data"]["repository"]["pullRequests"]
        # Stock macOS has Python 3.9, which has no datetime.UTC.
        return is_stalled(page, datetime.now(timezone.utc))  # noqa: UP017
    except (
        OSError,
        subprocess.SubprocessError,
        ValueError,
        LookupError,
        TypeError,
        AttributeError,
    ):
        return False


def authorized() -> bool:
    """The waiter outside Kory Code does not authorize the eventual merge."""
    return not (os.environ.get("KORY_CODE_SESSION_ID") or os.environ.get("KORY_CODE_ROOT"))


if __name__ == "__main__":
    args = sys.argv[1:]
    if args == ["probe"]:
        sys.exit(0 if confirmed_down() else 1)
    if len(args) == 2 and args[0] == "stalled":
        sys.exit(0 if reviews_stalled(args[1]) else 1)
    if len(args) == 4 and args[0] == "authorize":
        sys.exit(0 if authorized() else 1)
    sys.exit(2)

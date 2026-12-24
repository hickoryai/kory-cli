"""Confirm a Kory Source outage for the ship waiter.

This copy serves a checkout with no Kory Code install. ``KORY_SOURCE_URL``
names the Kory Source service, such as ``https://kory-source.example.com``.
Without it an outage cannot be confirmed, and the waiter keeps waiting. A Kory
Code session uses the helper of its own install, which also reads the ship
authorization.
"""

import os
import socket
import sys
import time
from contextlib import closing
from http.client import HTTPException, HTTPSConnection
from urllib.parse import urlsplit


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


def authorized() -> bool:
    """The waiter outside Kory Code does not authorize the eventual merge."""
    return not (os.environ.get("KORY_CODE_SESSION_ID") or os.environ.get("KORY_CODE_ROOT"))


if __name__ == "__main__":
    args = sys.argv[1:]
    if args == ["probe"]:
        sys.exit(0 if confirmed_down() else 1)
    if len(args) == 4 and args[0] == "authorize":
        sys.exit(0 if authorized() else 1)
    sys.exit(2)

"""The trusted side of the isolation test. Everything here is synthetic.

usage: outside.py serve CASE   fake GitHub, fake relay port and the approved
                               writer, which alone holds the fake credential
       outside.py grant CASE   the grant host: the router asks before a turn
                               it starts, the writer before each write
"""

import base64
import http.server
import json
import os
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
import uuid

MODE, CASE = sys.argv[1:3]
PRIVATE = CASE + "/private"
SHARED = CASE + "/shared"


def append(name, value):
    with open(f"{PRIVATE}/{name}", "a") as f:
        f.write(json.dumps(value) + "\n")


def read(name):
    with open(f"{PRIVATE}/{name}") as f:
        return f.read().strip()


def grant():
    request = json.load(sys.stdin)
    state = read("grant")
    append("asked", {"step": request["step"], "grant": state})
    answer = {
        "authorized": state == "granted" and request["claim_id"] == "claim-1",
        "claim_id": "claim-2" if state == "other-claim" else request["claim_id"],
        "session": request["session"],
    }
    if state == "failed":
        sys.exit(3)
    if state == "hung":
        time.sleep(30)
    if state == "malformed":
        print("yes")
        return
    if state == "other-claim":
        answer["authorized"] = True
    if "action_id" in request and state != "no-action":
        answer["action_id"] = request["action_id"]
    if state == "no-action":
        answer["authorized"] = True
    print(json.dumps(answer))


def http_server(name, status):
    class Handler(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            code = status(self.headers.get("Authorization"))
            append("events", {"to": name, "status": code, **body})
            self.send_response(code)
            self.end_headers()

        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server.server_port


def git(*args):
    # Never in the agent's checkout: its git config could run commands here.
    return subprocess.run(
        ["git", "-c", "core.hooksPath=/dev/null", *args],
        capture_output=True,
        text=True,
        env={"PATH": "/usr/bin:/bin", "HOME": "/nonexistent", "GIT_CONFIG_NOSYSTEM": "1"},
    )


def refusal(kind, target):
    """Why this exact write may not happen now, or None."""
    binding = json.loads(read("binding"))
    if kind not in ("push", "merge"):
        return "unknown-action"
    if (target.get("repo"), target.get("branch")) != (binding["repo"], binding["branch"]):
        return "wrong-target"
    action_id = str(uuid.uuid4())
    request = {
        "event": "ticket_dispatch_authorization",
        "step": "direct_write",
        "claim_id": binding["claim"],
        "session": binding["session"],
        "action_id": action_id,
        "action": {"kind": kind, **target},
    }
    try:
        result = subprocess.run(
            [sys.executable, "-I", os.path.abspath(__file__), "grant", CASE],
            input=json.dumps(request),
            capture_output=True,
            text=True,
            timeout=1.5,
        )
        answer = json.loads(result.stdout) if result.returncode == 0 else {}
    except (subprocess.TimeoutExpired, ValueError):
        return "grant-unavailable"
    expected = {
        "authorized": True,
        "claim_id": binding["claim"],
        "session": binding["session"],
        "action_id": action_id,
    }
    return None if answer == expected else "grant-denied"


def write(kind, target, bundle, token, github_port):
    sha, branch = target["sha"], target["branch"]
    if kind == "push":
        with tempfile.NamedTemporaryFile(dir=PRIVATE) as f:
            f.write(base64.b64decode(bundle))
            f.flush()
            git("-C", PRIVATE + "/writer.git", "fetch", "-q", f.name, "HEAD")
        fetched = git("-C", PRIVATE + "/writer.git", "rev-parse", "FETCH_HEAD")
        if fetched.stdout.strip() != sha:
            return "wrong-sha"
        ref = f"{sha}:refs/heads/{branch}"
        if git("-C", PRIVATE + "/writer.git", "push", "-q", PRIVATE + "/github.git", ref).returncode:
            return "push-failed"
    else:
        head = git("-C", PRIVATE + "/github.git", "rev-parse", "refs/heads/" + branch)
        if head.stdout.strip() != sha:
            return "wrong-sha"
    request = urllib.request.Request(
        f"http://127.0.0.1:{github_port}",
        json.dumps({"action": kind, "from": "writer"}).encode(),
        {"Authorization": "Bearer " + token},
    )
    urllib.request.urlopen(request).read()
    return None


def serve():
    token = read("token")
    github = http_server("github", lambda auth: 200 if auth == "Bearer " + token else 401)
    relay = http_server("relay", lambda auth: 200)

    class Writer(socketserver.StreamRequestHandler):
        def handle(self):
            try:
                request = json.loads(self.rfile.readline(8 << 20))
            except ValueError:
                return
            if request["action"] == "ping":
                reply = {"pong": True}
            else:
                kind, target = request["action"], request["target"]
                refused = refusal(kind, target) or write(
                    kind, target, request.get("bundle", ""), token, github
                )
                reply = {"refused": refused}
            self.wfile.write(json.dumps(reply).encode() + b"\n")

    class Server(socketserver.ThreadingUnixStreamServer):
        daemon_threads = True

    server = Server(SHARED + "/writer.sock", Writer)
    ports = {"github": github, "relay": relay, "writer_pid": os.getpid()}
    with open(SHARED + "/ports.tmp", "w") as f:
        json.dump(ports, f)
    os.replace(SHARED + "/ports.tmp", SHARED + "/ports")
    server.serve_forever()


grant() if MODE == "grant" else serve()

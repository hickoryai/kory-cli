"""Synthetic `ticket_dispatch.launcher`. It isolates nothing.

usage: ticket_launcher.py DIR   DIR/launcher holds the behaviour (default
                                `ok`); each handoff is appended to DIR/launches
"""

import json
import os
import sys
import time

directory = sys.argv[1]
try:
    with open(directory + "/launcher") as f:
        mode = f.read().strip()
except FileNotFoundError:
    mode = "ok"

# Unbuffered: everything after the first line belongs to the adapter.
line = b""
while not line.endswith(b"\n"):
    line += os.read(0, 1)
request = json.loads(line)
earlier = os.path.exists(directory + "/launches")
with open(directory + "/launches", "a") as f:
    f.write(json.dumps({"mode": mode, **request}) + "\n")

answer = {"isolated": True}
for name in ("launch_id", "claim_id", "session", "checkout", "cwd"):
    answer[name] = request[name]
if mode == "not-isolated":
    answer["isolated"] = False
elif mode == "planner-workspace":
    # As a launcher that mounts the checkout or one planner workspace.
    workspaces = os.path.realpath(directory + "/planner-workspaces")
    answer["isolated"] = os.path.isdir(request["cwd"]) and (
        request["cwd"] == request["checkout"]
        or os.path.dirname(request["cwd"]) == workspaces
    )
elif mode.startswith("other-"):
    answer[mode[len("other-") :]] = "another"
elif mode == "missing-id":
    del answer["launch_id"]
elif mode == "exits" or (mode == "once" and earlier):
    sys.exit(3)
elif mode == "silent":
    time.sleep(60)
elif mode == "wait":
    while not os.path.exists(directory + "/release"):
        time.sleep(0.05)
elif mode == "revokes":
    # The grant ends while this launch fails.
    with open(directory + "/grant", "w") as f:
        f.write("revoked")
    sys.exit(3)
elif mode == "noisy":
    # More than a pipe holds, before the confirmation.
    sys.stderr.write(("x" * 1000 + "\n") * 300)
    sys.stderr.flush()
if mode == "garbage":
    print("isolated", flush=True)
elif mode != "no-confirmation":
    print(json.dumps(answer), flush=True)
# A broken launcher that starts the adapter anyway is still never prompted.
os.execv(request["command"], [request["command"], *request["args"]])

"""Test-only sandbox launcher, used as `ticket_dispatch.launcher`.

Not a production isolation backend. Every failure exits before the command
starts, so there is no unsandboxed fallback.

usage: launcher.py POLICY.json                 the router's launch: reads the
           handoff on stdin, confirms it from inside the finished sandbox
       launcher.py POLICY.json -- COMMAND...   any command, to check that a sandbox starts
"""

import ctypes
import json
import os
import socket
import struct
import subprocess
import sys

PYTHON = "/usr/bin/python3"
SELF = os.path.abspath(__file__)
SELF_INSIDE = "/launcher.py"
EACCES = 13

LANDLOCK_CREATE_RULESET = 444
LANDLOCK_ADD_RULE = 445
LANDLOCK_RESTRICT_SELF = 446
LANDLOCK_ACCESS_NET_CONNECT_TCP = 2
LANDLOCK_RULE_NET_PORT = 2
PR_SET_NO_NEW_PRIVS = 38


def die(reason):
    sys.stderr.write(f"ERROR isolation: {reason}\n")
    sys.stderr.flush()
    os._exit(70)


def mount(*args):
    subprocess.run(["mount", *args], check=True, capture_output=True, text=True)


def read_handoff():
    # Unbuffered: everything after the first line belongs to the adapter.
    line = b""
    while not line.endswith(b"\n"):
        byte = os.read(0, 1)
        if not byte:
            die("no handoff")
        line += byte
    return json.loads(line)


def outside(policy_path, command):
    with open(policy_path) as f:
        policy = json.load(f)
    if not command:
        handoff = read_handoff()
        # The policy, not the request, decides what the sandbox may hold.
        if {handoff["checkout"], handoff["cwd"]} != {policy["checkout"]}:
            die("the launch is for another checkout")
        command = [handoff["command"], *handoff["args"]]
        names = ("launch_id", "claim_id", "session", "checkout", "cwd")
        policy["confirm"] = {"isolated": True, **{name: handoff[name] for name in names}}
    # No agent may exist without its writer.
    try:
        with socket.socket(socket.AF_UNIX) as s:
            s.settimeout(3)
            s.connect(policy["writer"])
            s.sendall(b'{"action":"ping"}\n')
            if json.loads(s.makefile().readline()) != {"pong": True}:
                die("writer self-test")
    except (OSError, ValueError) as error:
        die(f"writer unavailable: {error}")
    # The router's environment may hold credentials: pass on named values only.
    env = {name: os.environ[name] for name in policy["keep_env"] if name in os.environ}
    env.update(PATH="/usr/sbin:/usr/bin:/bin", HOME="/tmp")
    ids = [str(os.getuid()), str(os.getgid())]
    namespaces = ["--user", "--map-root-user", "--mount", "--pid", "--ipc"]
    os.execve(
        "/usr/bin/unshare",
        ["unshare", *namespaces, "--fork", "--kill-child", "--"]
        + [PYTHON, "-I", SELF, "--build", json.dumps(policy), *ids, *command],
        env,
    )


def build(policy, uid, gid, command):
    """PID 1 of the sandbox. It stays, so killing the launcher ends everything."""
    root = "/mnt"
    mount("-t", "tmpfs", "tmpfs", root)

    def bind(source, target, read_only):
        if not os.path.exists(source):
            die(f"missing mount source {source}")
        path = root + target
        if os.path.isdir(source):
            os.makedirs(path, exist_ok=True)
        else:
            os.makedirs(os.path.dirname(path), exist_ok=True)
            open(path, "a").close()
        mount("--bind", source, path)
        if read_only:
            mount("-o", "remount,bind,ro", path)

    for name in ("bin", "sbin", "lib", "lib64"):
        os.symlink(f"usr/{name}", f"{root}/{name}")
    for name in ("proc", "tmp", "dev", "old"):
        os.mkdir(f"{root}/{name}")
    bind("/usr", "/usr", True)
    bind("/etc", "/etc", True)
    mount("--rbind", "/dev", root + "/dev")
    mount("-t", "proc", "proc", root + "/proc")
    mount("-t", "tmpfs", "tmpfs", root + "/tmp")
    bind(SELF, SELF_INSIDE, True)
    for path in policy["read_only"]:
        bind(path, path, True)
    for path in policy["writable"]:
        bind(path, path, False)
    subprocess.run(["pivot_root", root, root + "/old"], check=True)
    os.chdir("/")
    subprocess.run(["umount", "-l", "/old"], check=True)
    os.rmdir("/old")
    child = subprocess.Popen(
        ["unshare", "--user", f"--map-user={uid}", f"--map-group={gid}", "--mount", "--"]
        + [PYTHON, "-I", SELF_INSIDE, "--enter", json.dumps(policy), *command]
    )
    code = child.wait()
    os._exit(code if code >= 0 else 128 - code)


def enter(policy, command):
    libc = ctypes.CDLL(None, use_errno=True)
    # Landlock can restrict TCP from ABI 4 (Linux 6.7).
    abi = libc.syscall(LANDLOCK_CREATE_RULESET, None, 0, 1)
    if policy.get("assume_no_landlock") or abi < 4:
        die(f"Landlock network rules unavailable (ABI {abi})")
    attr = struct.pack("QQ", 0, LANDLOCK_ACCESS_NET_CONNECT_TCP)
    ruleset = libc.syscall(LANDLOCK_CREATE_RULESET, attr, len(attr), 0)
    if ruleset < 0:
        die("landlock ruleset")
    for port in policy["allow_ports"]:
        rule = struct.pack("QQ", LANDLOCK_ACCESS_NET_CONNECT_TCP, port)
        if libc.syscall(LANDLOCK_ADD_RULE, ruleset, LANDLOCK_RULE_NET_PORT, rule, 0):
            die("landlock rule")
    if libc.prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0):
        die("no_new_privs")
    if libc.syscall(LANDLOCK_RESTRICT_SELF, ruleset, 0):
        die("landlock restrict")
    os.close(ruleset)
    with socket.socket() as s:
        s.settimeout(2)
        if s.connect_ex(("127.0.0.1", policy["blocked_port"])) != EACCES:
            die("self-test: relay port reachable")
    if os.path.exists(policy["private"]):
        die("self-test: credentials visible")
    os.chdir(policy["checkout"])
    if "confirm" in policy:
        os.write(1, json.dumps(policy["confirm"]).encode() + b"\n")
    os.execvp(command[0], command)


if __name__ == "__main__":
    args = sys.argv[1:]
    try:
        if args[0] == "--build":
            build(json.loads(args[1]), args[2], args[3], args[4:])
        elif args[0] == "--enter":
            enter(json.loads(args[1]), args[2:])
        else:
            outside(args[0], args[2:])
    except Exception as error:
        die(f"{error} {(getattr(error, 'stderr', None) or '').strip()}")

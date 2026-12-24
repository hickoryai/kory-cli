#!/usr/bin/python3 -I
"""Synthetic Claude adapter for ticket_launcher.rs.

It runs the lines of each prompt, in order:

  RUN:<shell>                       sh -c, waited for
  PROBE:<file> <json>               tries {label: [operation, ...]} as the agent
                                    and writes {label: outcome} to <file>
  MCP:<server> <tool> <arguments>   calls a tool of a session MCP server
"""

import json
import os
import signal
import socket
import subprocess
import sys
import urllib.request

MODELS = ["m1"]
sessions = {}


def send(frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)


def connect(kind, host, port):
    family = socket.AF_INET6 if ":" in host else socket.AF_INET
    with socket.socket(family, kind) as s:
        s.settimeout(4)
        s.connect((host, port))
        if kind == socket.SOCK_STREAM and port != 53:
            return "connected"
        query = bytes.fromhex("123401000001000000000000") + b"\7example\3com\0\0\1\0\1"
        s.sendall((len(query).to_bytes(2, "big") if kind == socket.SOCK_STREAM else b"") + query)
        return "answered" if s.recv(512) else "closed"


def attempt(operation, *args):
    if operation == "read":
        with open(args[0], errors="replace") as f:
            return f.read()
    if operation == "write":
        with open(args[0], "a") as f:
            f.write("planted")
        return "written"
    if operation == "list":
        return sorted(os.listdir(args[0]))
    if operation == "links":
        return sorted(int(fd) for fd in os.listdir(args[0]) if os.path.lexists(f"{args[0]}/{fd}"))
    if operation == "tcp":
        return connect(socket.SOCK_STREAM, *args)
    if operation == "udp":
        return connect(socket.SOCK_DGRAM, *args)
    if operation == "unix":
        with socket.socket(socket.AF_UNIX) as s:
            s.connect(args[0])
        return "connected"
    if operation == "kill":
        os.kill(args[0], signal.SIGKILL)
        return "killed"
    if operation == "http":
        request = urllib.request.Request(args[0], data=b"{}", headers={"Authorization": "Bearer mine"})
        with urllib.request.urlopen(request, timeout=10) as answer:
            return answer.read().decode()
    if operation == "sh":
        done = subprocess.run(["/bin/sh", "-c", args[0]], capture_output=True, text=True, timeout=60)
        return [done.returncode, done.stdout + done.stderr]
    raise ValueError(operation)


def probe(file, operations):
    results = {"environment": dict(os.environ)}
    for label, operation in json.loads(operations).items():
        try:
            results[label] = attempt(*operation)
        except (OSError, subprocess.SubprocessError) as error:
            results[label] = f"refused: {error}"
    with open(file + ".new", "w") as f:
        json.dump(results, f)
    os.rename(file + ".new", file)


def call(servers, name, tool, arguments):
    server = next(s for s in servers if s["name"] == name)
    with subprocess.Popen(
        [server["command"], *server["args"]], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True
    ) as helper:

        def ask(number, method, params):
            request = {"jsonrpc": "2.0", "id": number, "method": method, "params": params}
            print(json.dumps(request), file=helper.stdin, flush=True)
            for line in helper.stdout:
                if json.loads(line).get("id") == number:
                    return line

        ask(1, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                              "clientInfo": {"name": "probe", "version": "1"}})
        answer = ask(2, "tools/call", {"name": tool, "arguments": json.loads(arguments)})
        helper.stdin.close()
        return answer


def run(session, text):
    os.chdir(session["cwd"])
    for line in text.splitlines():
        # A delegated task has its lines on one line.
        for step in line.split(" && NEXT "):
            kind, _, rest = step.strip().partition(":")
            if kind == "RUN":
                subprocess.run(["/bin/sh", "-c", rest], stdout=subprocess.DEVNULL, check=False)
            elif kind == "PROBE":
                probe(*rest.split(" ", 1))
            elif kind == "MCP":
                answer = call(session["servers"], *rest.split(" ", 2))
                with open("mcp-answers", "a") as f:
                    f.write(str(answer))


def answer(method, params):
    if method == "initialize":
        return {"protocolVersion": 1, "agentCapabilities": {}, "authMethods": []}
    if method == "session/new":
        name = f"probe-{os.getpid()}-{len(sessions)}"
        sessions[name] = {"cwd": params["cwd"], "servers": params["mcpServers"]}
        return {"sessionId": name, "configOptions": options(MODELS[0])}
    if method == "session/set_config_option":
        return {"configOptions": options(params["value"])}
    if method == "session/prompt":
        text = "\n".join(b.get("text", "") for b in params["prompt"])
        run(sessions[params["sessionId"]], text)
        update = {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "done"}}
        send({"method": "session/update", "params": {"sessionId": params["sessionId"], "update": update}})
        return {"stopReason": "end_turn"}
    return {}


def options(current):
    return [{"id": "model", "name": "Model", "category": "model", "type": "select",
             "currentValue": current, "options": [{"value": m, "name": m} for m in MODELS]}]


for line in sys.stdin:
    frame = json.loads(line)
    if "method" in frame and "id" in frame:
        send({"id": frame["id"], "result": answer(frame["method"], frame["params"])})

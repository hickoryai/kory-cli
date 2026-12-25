"""What Kory Source installs in a repository, and whether it is intact.

``files.json`` names every shared file. ``copy`` paths belong to Kory Source
whole. ``merge`` paths belong to the repository, and Kory Source owns only its
own hook entries or its marked section in them. An installed repository also has
``installed.json``, which the installer writes: the hash of everything it put
there. The Kory Source repository holds the originals and has no such file.

The installer and the hooks share this module. It needs only Python 3.9, so it
runs on a stock macOS ``python3``.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
from pathlib import Path

import toml_reader

HOOK_DIR = ".agents/hooks/kory-source"
OWNED_DIRS = (HOOK_DIR, ".agents/plugins/kory-source")
LIST = HOOK_DIR + "/files.json"
LOCK = HOOK_DIR + "/installed.json"
INSTALLER = "scripts/install_shared_tooling.py"
# Every hook entry Kory Source owns runs this file, in every client's format.
HOOK_MARK = "hooks/kory-source/hook.py"
HOOK_NAME = "kory-source"
BEGIN = "<!-- kory-source:begin -->"
END = "<!-- kory-source:end -->"
# The MCP server entry. The name is the one the kory router's agent network looks for.
SERVER = "kory"
MCP_FILE = ".mcp.json"
TWICE = f"it defines the `{SERVER}` server twice, or adds keys to it outside the marked block"
# In a problem that only a person or an agent can repair.
BY_HAND = " needs a repair by hand: "
TOML_BEGIN = "# kory-source:begin"
TOML_END = "# kory-source:end"
KINDS = ("hooks", "named-hooks", "section", "mcp-json", "mcp-toml")


class StateError(ValueError):
    """A shared file or settings file that cannot be read safely.

    About a settings file it holds no text from that file: an agent reads it at session start.
    """


def _unique(pairs: list) -> dict:
    found = dict(pairs)
    if len(found) != len(pairs):
        raise StateError("the same key appears twice")
    return found


def load_json(text: str) -> dict:
    try:
        value = json.loads(text, object_pairs_hook=_unique)
    except StateError:
        raise
    except ValueError as exc:
        raise StateError(f"it is not valid JSON ({exc})") from exc
    if not isinstance(value, dict):
        raise StateError("it does not hold a JSON object")
    return value


def shared_files(root: Path) -> tuple[list[str], dict[str, str]]:
    """The ``copy`` paths and the ``merge`` paths with their kinds."""
    data = load_json((root / LIST).read_text(encoding="utf-8"))
    copy, merge = data.get("copy"), data.get("merge")
    if not isinstance(copy, list) or not isinstance(merge, dict):
        raise StateError(f"{LIST} needs a `copy` list and a `merge` object")
    for path in [*copy, *merge]:
        parts = path.split("/") if isinstance(path, str) else [""]
        if any(part in ("", ".", "..") for part in parts) or parts[0] == ".git":
            raise StateError(f"{LIST} names an unsafe path: {path!r}")
    for path, kind in merge.items():
        if kind not in KINDS:
            raise StateError(f"{LIST} gives {path} an unknown kind: {kind!r}")
    return copy, merge


def is_source(root: Path) -> bool:
    """Whether ``root`` is the Kory Source repository, which holds the originals."""
    return (root / INSTALLER).is_file() and not (root / LOCK).exists()


def is_installed(root: Path) -> bool:
    return (root / LIST).is_file() or (root / LOCK).is_file()


def digest(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def file_digest(path: Path) -> str | None:
    """The hash of a file or of a link's target, or None when it is missing."""
    try:
        if path.is_symlink():
            return digest(b"link:" + os.readlink(path).encode())
        return digest(path.read_bytes())
    except OSError:
        return None


def is_ours(handler: object) -> bool:
    return isinstance(handler, dict) and HOOK_MARK in str(handler.get("command", ""))


def section_span(text: str, kind: str = "section") -> tuple[int, int] | None:
    """Where the marked section starts and ends, or None when there is none."""
    begin, end = (TOML_BEGIN, TOML_END) if kind == "mcp-toml" else (BEGIN, END)
    begins = [m.start() for m in re.finditer(re.escape(begin), text)]
    ends = [m.end() for m in re.finditer(re.escape(end), text)]
    if not begins and not ends:
        return None
    if len(begins) != 1 or len(ends) != 1 or begins[0] > ends[0]:
        raise StateError(f"it needs exactly one {begin} line followed by one {end} line")
    return begins[0], ends[0]


def _servers(kind: str, text: str) -> dict:
    """The MCP servers in a client's settings file, by name."""
    if kind == "mcp-toml":
        key = "mcp_servers"
        try:
            servers = toml_reader.loads(text).get(key, {})
        except toml_reader.TwiceError as exc:
            ours = exc.path[:2] == [key, SERVER]
            raise StateError(TWICE if ours else f"it is not valid TOML ({exc})") from exc
        except toml_reader.TomlError as exc:
            raise StateError(f"it is not valid TOML ({exc})") from exc
    else:
        key = "mcpServers"
        servers = load_json(text).get(key, {})
    if not isinstance(servers, dict):
        raise StateError(f"its `{key}` value is not an object")
    return servers


def has_server(kind: str, text: str, address: str | None) -> bool:
    """Whether a file has a server of our name, or any server at ``address``."""
    servers = _servers(kind, text)
    urls = [str(s.get("url", "")) for s in servers.values() if isinstance(s, dict)]
    if kind == "mcp-json":
        # `${VARIABLE:-address}` is at that address unless a person sets the variable.
        urls = [re.sub(r"\$\{\w+:-([^}]*)\}", r"\1", url) for url in urls]
    return SERVER in servers or (address is not None and address in urls)


def owned(kind: str, text: str) -> object:
    """The Kory Source part of a merged file, or None when it has none."""
    if kind in ("section", "mcp-toml"):
        span = section_span(text, kind)
        if span and kind == "mcp-toml":
            # The markers are comments, so a key after the last one can still be in our table, and
            # a block inside a string defines nothing. What a client reads must be the block alone.
            alone = _servers(kind, text[span[0] : span[1]])
            if _servers(kind, text).get(SERVER) != alone.get(SERVER):
                raise StateError(TWICE)
        return text[span[0] : span[1]].replace("\r\n", "\n") if span else None
    if kind == "mcp-json":
        return _servers(kind, text).get(SERVER)
    data = load_json(text)
    if kind == "named-hooks":
        return data.get(HOOK_NAME)
    hooks = data.get("hooks", {})
    if not isinstance(hooks, dict):
        raise StateError("its `hooks` value is not an object")
    found: dict = {}
    for event, groups in hooks.items():
        if not isinstance(groups, list):
            raise StateError("an event in its `hooks` value is not a list")
        for group in groups:
            handlers = group.get("hooks") if isinstance(group, dict) else None
            ours = [h for h in handlers if is_ours(h)] if isinstance(handlers, list) else []
            if ours:
                found.setdefault(event, []).append({**group, "hooks": ours})
    return found or None


def owned_digest(value: object) -> str:
    return digest(json.dumps(value, sort_keys=True).encode())


def source_digest(root: Path, copy: list, entries: dict) -> str:
    """The version of the originals in ``root``: every shared file and every entry.

    The installer records it before it leaves out any entry for one repository, so it is
    the same in every repository installed from the same originals.
    """
    return owned_digest(
        {
            "entries": {p: [kind, owned_digest(ours)] for p, (kind, ours) in entries.items()},
            "files": {p: file_digest(root / p) for p in copy},
        }
    )


def recorded_source(text: str) -> str | None:
    """The version in an ``installed.json`` text, or None when it records none."""
    try:
        source = load_json(text).get("source")
    except ValueError:
        return None
    return source if isinstance(source, str) else None


def lock_record(root: Path) -> dict:
    """What the installer recorded here. An unreadable or missing record counts as none."""
    try:
        lock = load_json((root / LOCK).read_text(encoding="utf-8"))
        return lock | {"files": dict(lock["files"]), "entries": dict(lock["entries"])}
    except (OSError, KeyError, TypeError, ValueError):
        return {"files": {}, "entries": {}}


def no_connection(root: Path, client: str) -> str | None:
    """Why ``client`` gets no MCP server here, or None when it does.

    ``problems`` reports an entry that the installer wrote and that is now missing or changed.
    """
    if client == "agy":
        return None  # Its file is copied whole.
    path = ".codex/config.toml" if client == "codex" else MCP_FILE
    lock = lock_record(root)
    if path in lock["entries"]:
        return None
    try:
        text = (root / path).read_text(encoding="utf-8")
        if has_server(shared_files(root)[1][path], text, lock.get("mcp_url")):
            return None
    except (OSError, KeyError, ValueError):
        pass
    return f"{path} has no Kory Source connection entry."


def problems(root: Path) -> list[str]:
    """Shared files that are missing, or differ from what the installer last wrote."""
    if is_source(root) or not is_installed(root):
        return []
    try:
        lock = load_json((root / LOCK).read_text(encoding="utf-8"))
        files, entries = dict(lock["files"]), dict(lock["entries"])
        for entry in entries.values():
            kind, expected = entry
            if kind not in KINDS or not isinstance(expected, str):
                raise ValueError("an entry is damaged")
    except FileNotFoundError:
        return [f"{LOCK} is missing"]
    except (OSError, KeyError, TypeError, ValueError):
        return [f"{LOCK} cannot be read"]
    found = []
    for path, expected in sorted(files.items()):
        actual = file_digest(root / path)
        if actual is None:
            found.append(f"{path} is missing")
        elif actual != expected:
            found.append(f"{path} is not the installed version")
    for path, (kind, expected) in sorted(entries.items()):
        try:
            value = owned(kind, (root / path).read_text(encoding="utf-8"))
        except FileNotFoundError:
            value = None
        except OSError:
            found.append(f"{path} cannot be read")
            continue
        except ValueError as exc:  # The installer refuses this file too.
            found.append(f"{path}{BY_HAND}{exc}")
            continue
        if value is None:
            found.append(f"{path} has no Kory Source entries")
        elif owned_digest(value) != expected:
            found.append(f"the Kory Source entries in {path} are not the installed version")
    return found

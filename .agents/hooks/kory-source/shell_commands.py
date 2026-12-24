"""Find the files a shell command removes or writes.

This reads common commands. It is not a shell: a program that writes files by
itself (an interpreter script, ``git apply``, a build) is not seen here.
"""

from __future__ import annotations

import os
import re

# Stands for text only the shell knows, such as an unset variable's value.
UNKNOWN = "\ufffc"
_ASSIGN = re.compile(r"([A-Za-z_]\w*)=(.*)", re.S)
_KEYWORDS = {"if", "then", "elif", "else", "do", "while", "until", "!", "{", "}", "time"}
_OPENS = {"if", "while", "until", "for", "case", "select", "{"}
_CLOSES = {"fi", "done", "esac", "}"}
_WRAPPERS = {"sudo", "env", "command", "nohup", "nice", "timeout", "exec", "builtin", "xargs"}
_WRAPPER_VALUES = {
    "sudo": {"-u", "-g"},
    "nice": {"-n"},
    "timeout": {"-s", "-k"},
    "xargs": {"-I", "-n", "-P", "-L", "-d"},
}
SHELLS = {"sh", "bash", "zsh", "dash", "ksh"}
_INTERPRETER = re.compile(r"(?:python|pypy|node|deno|bun|ruby|perl|php|uv)[\d.]*")
_REMOVERS = {"rm", "rmdir", "unlink", "shred", "trash"}
_COPIERS = {"cp", "install", "ln", "rsync"}
_ROOT_COMMAND = "git rev-parse --show-toplevel"


class Unreadable(Exception):
    """A text cannot be read before the shell runs the command."""


class Command:
    def __init__(self) -> None:
        self.words: list[str] = []
        self.writes: list[tuple[str, str]] = []  # (mode, path) of each output redirect
        self.stdin = ""
        # The operators around it, the subshells it is in, and the one before the innermost.
        self.before = self.after = self.outer = ""
        self.group: tuple[int, ...] = ()
        self.in_block = False  # In an if, a loop, a case, a function or braces.
        self.depth = 0  # How many such blocks the operator before it is in.


class _Reader:
    def __init__(self, text: str, names: dict[str, str]):
        self.text, self.names, self.at = text, names, 0
        self.done: list[Command] = []
        self.now = Command()
        self.heredocs: list[tuple[str, Command]] = []
        self.group: tuple[int, ...] = ()
        self.groups = self.blocks = 0

    def enter(self) -> tuple[int, ...]:
        self.groups += 1
        return (*self.group, self.groups)

    def end(self, operator: str = "") -> None:
        words, last = self.now.words, self.now
        empty = not words and not last.writes
        while words:
            self.blocks += words[0] in _OPENS
            self.blocks -= words[0] in _CLOSES and self.blocks > 0
            if words[0] not in _KEYWORDS:
                break
            words.pop(0)
        last.after, last.group, last.in_block = operator, self.group, self.blocks > 0
        while words and (found := _ASSIGN.fullmatch(words[0])):
            if len(words) == 1 or words[1:2] and _ASSIGN.fullmatch(words[1]):
                self.names[found.group(1)] = found.group(2)
            words.pop(0)
        if words[:1] == ["export"]:
            for word in words[1:]:
                if found := _ASSIGN.fullmatch(word):
                    self.names[found.group(1)] = found.group(2)
        if words or self.now.writes:
            self.done.append(last)
        self.now = Command()
        # A line may break after an operator, which still joins the two commands.
        self.now.before = last.before if empty and operator == "\n" else operator
        self.now.depth = last.depth if empty and operator == "\n" else self.blocks
        self.now.outer = last.outer if empty else ""
        if operator == "(":
            self.group = self.enter()
            self.now.outer = last.outer if last.before == "(" else last.before
        elif operator == ")":
            self.group = self.group[:-1]

    def skip_heredocs(self) -> None:
        """Called just after a newline: take the bodies of the heredocs before it."""
        for mark, command in self.heredocs:
            lines = []
            while self.at < len(self.text):
                stop = self.text.find("\n", self.at)
                stop = len(self.text) if stop < 0 else stop
                line = self.text[self.at : stop]
                self.at = stop + 1
                if line.strip("\t") == mark:
                    break
                lines.append(line)
            command.stdin = "\n".join(lines)
        self.heredocs = []

    def expand(self) -> str:
        """The value of the ``$`` expansion or backquote at the cursor."""
        text, start = self.text, self.at
        if text[start] == "`" or text.startswith("$(", start):
            if text[start] == "`":
                stop = text.find("`", start + 1)
                inner = text[start + 1 : stop if stop > 0 else len(text)]
                self.at = stop + 1 if stop > 0 else len(text)
            else:
                stop, depth = start + 2, 1
                while stop < len(text) and depth:
                    depth += {"(": 1, ")": -1}.get(text[stop], 0)
                    stop += 1
                inner, self.at = text[start + 2 : stop - 1], stop
            if inner.split("2>")[0].strip() == _ROOT_COMMAND:
                return self.names.get("ROOT/", UNKNOWN)
            commands, group = parse(inner, self.names), self.enter()
            for command in commands:
                command.outer = command.outer if command.group else self.now.before
                command.depth += self.now.depth
                command.group = (*group, *command.group)
            self.done += commands
            return UNKNOWN
        found = re.compile(r"\$(?:\{(\w+)[^}]*\}|(\w+))").match(text, start)
        if not found:
            self.at += 1
            return "$"
        self.at = found.end()
        return self.names.get(found.group(1) or found.group(2), UNKNOWN)

    def word(self) -> str:
        text, out = self.text, []
        if text[self.at] == "~" and re.match(r"~(?=[/\s]|$)", text[self.at :]):
            out.append(self.names.get("HOME", "~"))
            self.at += 1
        while self.at < len(text):
            char = text[self.at]
            if char in " \t\r\n;&|()<>":
                break
            if char == "\\":
                if text[self.at + 1 : self.at + 2] != "\n":
                    out.append(text[self.at + 1 : self.at + 2])
                self.at += 2
            elif char == "'":
                stop = text.find("'", self.at + 1)
                stop = len(text) if stop < 0 else stop
                out.append(text[self.at + 1 : stop])
                self.at = stop + 1
            elif char == '"':
                self.at += 1
                while self.at < len(text) and text[self.at] != '"':
                    if text[self.at] == "\\" and text[self.at + 1 : self.at + 2] in '\\"$`\n':
                        out.append(text[self.at + 1 : self.at + 2].strip("\n"))
                        self.at += 2
                    elif text[self.at] in "$`":
                        out.append(self.expand())
                    else:
                        out.append(text[self.at])
                        self.at += 1
                self.at += 1
            elif char in "$`":
                out.append(self.expand())
            else:
                out.append(char)
                self.at += 1
        return "".join(out)

    def blanks(self) -> None:
        while self.text[self.at : self.at + 1] in (" ", "\t", "\r"):
            self.at += 1

    def redirect(self) -> None:
        found = re.compile(r"&>>|&>|<<<|<<-|<<|<>|<&|>>|>\||>&|<|>").match(self.text, self.at)
        op = found.group() if found else ">"
        self.at += len(op)
        self.blanks()
        target = self.word() if self.at < len(self.text) else ""
        if op in ("<<", "<<-"):
            self.heredocs.append((target, self.now))
        elif op == "<<<":
            self.now.stdin = target
        elif op.startswith(("&>", ">")) and not re.fullmatch(r"\d+|-|", target):
            self.now.writes.append(("append" if op.endswith(">>") else "write", target))

    def read(self) -> list[Command]:
        text = self.text
        while self.at < len(text):
            char = text[self.at]
            if char in " \t\r":
                self.at += 1
            elif char == "\n":
                self.at += 1
                pending = self.heredocs
                self.end("\n")
                self.heredocs = pending
                self.skip_heredocs()
            elif text.startswith("\\\n", self.at):
                self.at += 2
            elif char == "#":
                stop = text.find("\n", self.at)
                self.at = len(text) if stop < 0 else stop
            elif char in "<>" or text.startswith("&>", self.at):
                self.redirect()
            elif char in ";&|()":
                found = re.compile(r"&&|\|\||\|&|.").match(text, self.at)
                operator = found.group() if found else char
                self.at += len(operator)
                self.end(operator)
            else:
                word = self.word()
                if not (word.isdigit() and text[self.at : self.at + 1] in ("<", ">")):
                    self.now.words.append(word)
        self.end()
        return self.done


def parse(text: str, names: dict[str, str]) -> list[Command]:
    return _Reader(text, names).read()


def _unwrap(words: list[str]) -> list[str]:
    while words and (name := os.path.basename(words[0])) in _WRAPPERS:
        words = words[1:]
        while words and (words[0].startswith("-") or _ASSIGN.fullmatch(words[0])):
            words = words[2 if words[0] in _WRAPPER_VALUES.get(name, ()) else 1 :]
        if name == "timeout":
            words = words[1:]
    return words


def _plain(args: list[str]) -> list[str]:
    """The arguments that are not options."""
    if "--" in args:
        cut = args.index("--")
        return [a for a in args[:cut] if not a.startswith("-")] + args[cut + 1 :]
    return [a for a in args if not a.startswith("-")]


def _has(args: list[str], letters: str, *names: str) -> bool:
    short = re.compile(rf"-[A-Za-z]*[{letters}]")
    return any(a in names or short.match(a) and not a.startswith("--") for a in args)


def _onto(args: list[str], recursive: bool) -> list[tuple[str, str]]:
    """What ``cp a b dest`` writes: ``dest`` itself, or the same names inside it."""
    plain = _plain(args)
    into = next((args[i + 1] for i, a in enumerate(args[:-1]) if a == "-t"), None)
    into = into or next((a.split("=", 1)[1] for a in args if a.startswith("--target-dir")), None)
    if into is None and len(plain) < 2:
        return []
    sources, dest = (plain, into) if into else (plain[:-1], plain[-1])
    mode = "remove" if recursive else "write"
    inside = [(mode, os.path.join(str(dest), os.path.basename(s.rstrip("/")))) for s in sources]
    return [("write", str(dest)), *inside]


def _find(args: list[str]) -> list[tuple[str, str]]:
    stop = next((i for i, a in enumerate(args) if a.startswith(("-", "(", "!"))), len(args))
    then = args[stop:]
    runs = [then[i + 1] for i, a in enumerate(then[:-1]) if a in ("-exec", "-execdir", "-ok")]
    if "-delete" not in then and not any(os.path.basename(r) in _REMOVERS for r in runs):
        return []
    names = [then[i + 1] for i, a in enumerate(then[:-1]) if a in ("-name", "-iname")]
    return [("find:" + "\n".join(names), start) for start in args[:stop] or ["."]]


def _operations(words: list[str]) -> list[tuple[str, str]]:
    name, args = os.path.basename(words[0]), words[1:]
    if name in _REMOVERS:
        return [("remove", a) for a in _plain(args)]
    if name == "mv":
        sources = _plain(args)[:-1] if "-t" not in args else _plain(args)
        return [("remove", s) for s in sources] + _onto(args, recursive=True)
    if name in _COPIERS:
        return _onto(args, recursive=_has(args, "rRa", "--recursive", "--archive"))
    if name == "tee":
        mode = "append" if _has(args, "a", "--append") else "write"
        return [(mode, a) for a in _plain(args)]
    if name == "truncate":
        return [("write", a) for a in _plain(args)]
    if name in ("perl", "ruby"):
        # The rest of -Mstrict, -Ilib or -rjson is a name, not more flags.
        args = [a for a in args if not re.match(r"-[MmIr]\w", a)]
    if name in ("sed", "gsed", "perl", "ruby") and _has(args, "i", "--in-place"):
        return [("write", a) for a in _plain(args)]
    if name == "sed" and any(a.startswith("--in-place") for a in args):
        return [("write", a) for a in _plain(args)]
    if name == "dd":
        return [("write", a[3:]) for a in args if a.startswith("of=")]
    if name == "chmod":
        return [("chmod", a) for a in _plain(args)[1:]]
    if name == "find":
        return _find(args)
    if name == "git" and args[:1] == ["rm"]:
        return [("remove", a) for a in _plain(args[1:])]
    if name == "git" and args[:1] == ["mv"]:
        return [("remove", a) for a in _plain(args[1:])[:-1]] + _onto(args[1:], recursive=True)
    return []


def scripts(text: str, depth: int = 0) -> list[str]:
    """The words and input of each interpreter ``text`` runs. Such a program can write by itself."""
    found: list[str] = []
    for command in parse(text, {"HOME": os.path.expanduser("~")}):
        words = _unwrap(command.words)
        name = os.path.basename(words[0]) if words else ""
        if _INTERPRETER.fullmatch(name):
            found.append("\n".join([*words, command.stdin]))
        elif name in SHELLS and depth < 4:
            flag = next((i for i, w in enumerate(words) if re.fullmatch(r"-[a-z]*c", w)), None)
            script = command.stdin if flag is None else "".join(words[flag + 1 : flag + 2])
            found += scripts(script, depth + 1)
    return found


# These change no file, so a file read after them is the one on disk now.
_READERS = {
    *("cd", "pushd", "echo", "printf", "export", "set", "test", "[", "true", ":", "cat", "jq"),
    *("ls", "head", "tail", "wc", "sleep", "pwd", "date", "grep", "linear", "popd"),
    *_CLOSES,
}


class Run:
    """One simple command, with what is known about its input before the shell runs."""

    def __init__(self, words: list[str], stdin: str, folder: str, settled: bool, quoted: bool):
        self.words, self.stdin, self.folder = words, stdin, folder
        self.settled, self.quoted = settled, quoted

    def file(self, path: str) -> str:
        """The text of ``path`` as this command will read it."""
        if path == "-":
            return self.stdin_text()
        if not self.settled:
            raise Unreadable("the same command can change its file first")
        full = os.path.join(self.folder, os.path.expanduser(path))
        if UNKNOWN in path:
            raise Unreadable("the name of its file is built by the shell")
        if UNKNOWN in full:
            raise Unreadable("the folder of its file is not certain: name its full path")
        try:
            with open(full, encoding="utf-8") as file:
                return file.read()
        except (OSError, ValueError) as exc:
            raise Unreadable(f"the file {path} cannot be read ({type(exc).__name__})") from None

    def stdin_text(self) -> str:
        # The shell fills in a heredoc only when its mark has no quotes.
        filled = UNKNOWN in self.stdin or not self.quoted and re.search(r"[$`]", self.stdin)
        if not self.stdin or filled:
            raise Unreadable("its input comes from another command or is built by the shell")
        return self.stdin


class _Folders:
    """The folder each command starts in, or UNKNOWN when a ``cd`` may not have run."""

    def __init__(self, cwd: str):
        # By subshell: its folder, whether this list of commands moved, and whether it might not.
        self.known: dict[tuple[int, ...], tuple[str, bool, bool]] = {(): (cwd, False, False)}

    def _step(self, group: tuple[int, ...], operator: str, depth: int) -> None:
        """Take the operator before a command into account."""
        folder, moved, maybe = self.known[group]
        if operator not in ("&&", "|", "|&"):
            # Another list starts. "a && cd b" may not have moved, and "cd b && c &" did not.
            folder = UNKNOWN if maybe or moved and operator == "&" else folder
            # Inside a block, the list around the block goes on.
            moved = moved and (operator == "||" or depth > 0)
            maybe = False
        self.known[group] = (folder, moved, maybe)

    def enter(self, command: Command) -> str:
        group = command.group
        if group in self.known:
            self._step(group, command.before, command.depth)
        else:
            around = next(
                group[:size] for size in range(len(group), -1, -1) if group[:size] in self.known
            )
            self._step(around, command.outer, command.depth)
            self.known[group] = (self.known[around][0], False, False)
        return self.known[group][0]

    def move(self, command: Command, words: list[str]) -> None:
        folder = self.known[command.group][0]
        name, plain = os.path.basename(words[0]), _plain(words[1:])
        to = "".join(plain[:1])
        dashed = any(w[:1] == "-" for w in words[1:])
        if name == "popd" or to == "-" or name == "pushd" and (dashed or to[:1] in ("", "+")):
            to = UNKNOWN  # The shell's own list of folders decides.
        # The shell refuses two folders or an unknown option, and stays where it is.
        flags = words[1 : words.index("--") if "--" in words else None]
        wrong = [w for w in flags if w[:1] == "-" and not re.fullmatch(r"-[LPe@]+", w)]
        to = UNKNOWN if wrong or len(plain) > 1 else to or os.path.expanduser("~")
        pipe = ("|", "|&")
        if command.in_block or command.before in ("||", *pipe) or command.after in ("&", *pipe):
            to = UNKNOWN
            folder = ""
        maybe = command.before == "&&"
        self.known[command.group] = (os.path.join(folder, to), True, maybe)


def runs(text: str, cwd: str, depth: int = 0) -> list[Run]:
    """Every simple command of ``text`` in order, also inside ``bash -c`` and ``eval``."""
    marks = re.findall(r"(?<!<)<<(?!<)-?\s*(.)", text)
    quoted = bool(marks) and all(mark in "\\'\"" for mark in marks)
    found: list[Run] = []
    folders, settled = _Folders(cwd), True
    for command in parse(text, {"HOME": os.path.expanduser("~"), "PWD": cwd}):
        folder = folders.enter(command)
        settled = settled and all(path == "/dev/null" for _, path in command.writes)
        words = _unwrap(command.words)
        if not words:
            continue
        name = os.path.basename(words[0])
        if name in ("cd", "pushd", "popd"):
            folders.move(command, words)
        elif name in SHELLS | {"eval"} and depth < 4:
            flag = next((i for i, w in enumerate(words) if re.fullmatch(r"-[a-z]*c", w)), None)
            script = command.stdin if flag is None else "".join(words[flag + 1 : flag + 2])
            inner = runs(" ".join(words[1:]) if name == "eval" else script, folder, depth + 1)
            for run in inner:
                run.settled = run.settled and settled
            found += inner
        else:
            found.append(Run(words, command.stdin, folder, settled, quoted))
        writes = name == "curl" and any(re.match(r"-[a-zA-Z]*[oO]|--(?:out|rem)", w) for w in words)
        settled = settled and (name in _READERS or name == "curl" and not writes)
    return found


def operations(text: str, cwd: str, root: str | None = None, depth: int = 0) -> list:
    """Every ``(mode, path, folder)`` of ``text``.

    ``mode`` is ``remove``, ``write``, ``append``, ``chmod`` or ``find:<names>``.
    ``folder`` is where a relative path starts: ``cd`` in the command is followed.
    """
    names = {"HOME": os.path.expanduser("~"), "PWD": cwd}
    if root:
        names.update({"ROOT/": root, "CLAUDE_PROJECT_DIR": root})
    found: list[tuple[str, str, str]] = []
    folder = cwd
    for command in parse(text, names):
        found += [(mode, path, folder) for mode, path in command.writes]
        words = _unwrap(command.words)
        if not words:
            continue
        name = os.path.basename(words[0])
        if name in ("cd", "pushd"):
            folder = os.path.join(folder, (_plain(words[1:]) or [names["HOME"]])[0])
        elif name == "eval" and depth < 4:
            found += operations(" ".join(words[1:]), folder, root, depth + 1)
        elif name in SHELLS and depth < 4:
            flag = next((i for i, w in enumerate(words) if re.fullmatch(r"-[a-z]*c", w)), None)
            script = command.stdin if flag is None else "".join(words[flag + 1 : flag + 2])
            found += operations(script, folder, root, depth + 1)
        else:
            here = folder
            if name == "git" and words[1:2] == ["-C"] and len(words) > 3:
                here, words = os.path.join(folder, words[2]), [words[0], *words[3:]]
            found += [(mode, path, here) for mode, path in _operations(words)]
    return found

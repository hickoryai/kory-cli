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
# A pipe before or after one of these is for every command up to its end.
_BLOCKS = {
    "if": "fi",
    "case": "esac",
    "{": "}",
    **dict.fromkeys(("for", "while", "until", "select"), "done"),
}
_OPENS, _CLOSES = set(_BLOCKS), set(_BLOCKS.values())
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
        self.output: list[str] = []  # The one of them that takes standard output, if any.
        self.onto_file: dict[str, str] = {}  # Its descriptors that write to a file.
        self.stdin = ""
        # The operators around it, the subshells it is in, and the one before the innermost.
        self.before = self.after = self.outer = ""
        self.group: tuple[int, ...] = ()
        self.in_block = False  # In an if, a loop, a case, a function or braces.
        self.depth = 0  # How many such blocks the operator before it is in.
        self.sure = True  # It runs whatever the commands before it return.
        self.source: object | None = None  # The pipe it reads, and the one it writes to.
        self.pipe: object | None = None
        self.opened: dict[str, str] = {}  # Its descriptors that read, each with its file.
        self.input = ""  # The file that its standard input reads, if any.
        self.fed: Command | None = None  # Holds the input redirect of its group.
        self.onto: Command | None = None  # Holds the output redirects of its group.


class _Reader:
    def __init__(self, text: str, names: dict[str, str]):
        self.text, self.names, self.at = text, names, 0
        self.done: list[Command] = []
        self.now = Command()
        self.heredocs: list[tuple[str, Command]] = []
        self.group: tuple[int, ...] = ()
        self.groups = self.blocks = 0
        self.number = ""  # Written before a redirect, as the 2 of ``2>file``.
        self.parts: list[tuple[str, int, object | None]] = []  # (end, first command, pipe)
        self.source: object | None = None
        self.first = 0  # Where this part of a pipeline starts in ``done``.
        self.closed = False  # It is a whole group, so what follows are its redirects.
        self.skips = False  # This pipeline is after ``&&`` or ``||``, so it may not run.
        self.around: list[bool] = []  # The same for each subshell around it.

    def open(self, end: str) -> None:
        self.parts.append((end, len(self.done), self.source))
        self.closed = False

    def close(self, end: str) -> None:
        if self.parts and self.parts[-1][0] == end:
            _, self.first, self.source = self.parts.pop()
            self.closed = True

    def connect(self, mark: str) -> None:
        """Called after each separator: what the next command reads."""
        if mark in ("|", "|&"):
            self.source = object()
            for command in self.done[self.first :]:
                command.pipe = command.pipe or self.source
        elif mark == "\n" and self.first == len(self.done):
            return  # A line may end just after its ``|``.
        else:
            self.source = self.parts[-1][2] if self.parts else None
        self.first, self.closed = len(self.done), False

    def redirect_group(self, by: Command) -> None:
        for command in self.done[self.first :]:
            if by.output and not command.output and command.pipe is None:
                command.onto = command.onto or by
            if by.source and command.source is self.source:
                command.source, command.input, command.fed = by.source, by.input, by

    def sure(self) -> bool:
        return not (self.blocks or self.skips or any(self.around))

    def enter(self) -> tuple[int, ...]:
        self.groups += 1
        return (*self.group, self.groups)

    def end(self, operator: str = "") -> None:
        words, last = self.now.words, self.now
        empty = not words and not last.writes
        while words:
            self.blocks += words[0] in _OPENS
            self.blocks -= words[0] in _CLOSES and self.blocks > 0
            if words[0] in _BLOCKS:
                self.open(_BLOCKS[words[0]])
            self.close(words[0])
            if words[0] not in _KEYWORDS:
                break
            words.pop(0)
        last.after, last.group, last.in_block = operator, self.group, self.blocks > 0
        last.sure = self.sure()
        while words and (found := _ASSIGN.fullmatch(words[0])):
            if len(words) == 1 or words[1:2] and _ASSIGN.fullmatch(words[1]):
                self.names[found.group(1)] = found.group(2)
            words.pop(0)
        if words[:1] == ["export"]:
            for word in words[1:]:
                if found := _ASSIGN.fullmatch(word):
                    self.names[found.group(1)] = found.group(2)
        if self.closed and (not words or words[0] in _CLOSES):
            self.redirect_group(last)
        if words or self.now.writes:
            last.source = last.source or self.source
            self.done.append(last)
        self.now = Command()
        # A line may break after an operator, which still joins the two commands.
        self.now.before = last.before if empty and operator == "\n" else operator
        self.now.depth = last.depth if empty and operator == "\n" else self.blocks
        self.now.outer = last.outer if empty else ""
        if operator == "(":
            self.group = self.enter()
            self.around.append(self.skips)
            self.skips = False
            self.now.outer = last.outer if last.before == "(" else last.before
            self.open(")")
        elif operator == ")":
            self.group = self.group[:-1]
            self.skips = self.around.pop() if self.around else False
            self.close(")")
        else:
            if operator not in ("|", "|&") and not (empty and operator == "\n"):
                self.skips = operator in ("&&", "||")
            self.connect(operator)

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
                command.sure = command.sure and self.sure()
                command.group = (*group, *command.group)
                command.pipe = command.pipe or object()  # Its output becomes a word.
            self.done += commands
            return self.made(commands)
        found = re.compile(r"\$(?:\{(\w+)[^}]*\}|(\w+))").match(text, start)
        if not found:
            self.at += 1
            return "$"
        self.at = found.end()
        return self.names.get(found.group(1) or found.group(2), UNKNOWN)

    def made(self, commands: list[Command]) -> str:
        """The folder that ``$(mktemp -d)`` prints, as far as it is known."""
        words = commands[-1].words if commands else []
        if words[:1] != ["mktemp"] or "TMPDIR" not in self.names:
            return UNKNOWN
        name = next((w for w in words[1:] if "XXX" in w and not w.startswith("-")), "")
        # A template alone starts at the current folder, not at the temporary one.
        folder = "" if name else self.names["TMPDIR"]
        for at, word in enumerate(words[1:], 1):
            if into := re.fullmatch(r"-[a-oq-z]*p(.*)", word):  # Also ``-dp/tmp``.
                folder = into[1] or "".join(words[at + 1 : at + 2]) or self.names["TMPDIR"]
            elif re.fullmatch(r"-[a-z]*t|--tmpdir(?:=.*)?", word):
                folder = word.partition("=")[2] or self.names["TMPDIR"]
        name = name or "mktemp"
        return name if name.startswith(("/", UNKNOWN)) else os.path.join(folder, name)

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
        number, self.number = self.number, ""
        self.at += len(op)
        self.blanks()
        target = self.word() if self.at < len(self.text) else ""
        opens = op in ("<", "<>", "<<", "<<-", "<<<") or op == "<&" and target in self.now.opened
        if opens:
            files = self.now.opened
            file = files[target] if op == "<&" else target if op in ("<", "<>") else ""
            files[number or "0"] = file
            if number in ("", "0"):
                self.now.source = object()  # Its input is not the pipe before it.
                self.now.input = file
        if op in ("<<", "<<-"):
            self.heredocs.append((target, self.now))
        elif op == "<<<":
            self.now.stdin = target
        elif op.startswith(("&>", ">")):
            files = self.now.onto_file
            if not target or op == ">&" and re.fullmatch(r"\d*-?", target):
                # ``1>&3``: the same file as 3 has now.
                files[number or "1"] = files.get(target.rstrip("-"), "")
            else:
                self.now.writes.append(("append" if op.endswith(">>") else "write", target))
                files[number or "1"] = target
                if op.startswith("&") or op == ">&":
                    files["2"] = target
            self.now.output = [files["1"]] if files.get("1") else []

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
                if word.isdigit() and text[self.at : self.at + 1] in ("<", ">"):
                    self.number = word
                else:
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


class Step:
    """One simple command, without its wrappers, and the folder it runs in."""

    def __init__(self, words: list[str], command: Command, folder: str):
        self.words, self.folder = words, folder
        self.writes = command.writes
        self.output = [(path, folder) for path in command.output]  # Where its output goes.
        self.source, self.pipe = command.source, command.pipe
        self.input = (command.input, folder)  # The file it reads, empty if there is none.
        self.sure = command.sure


def steps(text: str, cwd: str, names: dict[str, str] | None = None, depth: int = 0) -> list[Step]:
    """Every simple command of ``text`` in order, also inside ``bash -c`` and ``eval``."""
    home = os.path.expanduser("~")
    temp = os.environ.get("TMPDIR") or "/tmp"
    names = {"HOME": home, "TMPDIR": temp, **(names or {}), "PWD": cwd}
    found: list[Step] = []
    folders = {(): cwd}
    starts: dict[int, str] = {}  # Where a group starts, which is where its redirects open.
    for command in parse(text, names):
        group = command.group
        while group not in folders:
            group = group[:-1]
        folder = starts.get(id(command), folders[group])
        for by in (command.onto, command.fed):
            if by and id(by) not in starts:
                near = by.group
                while near not in folders:
                    near = near[:-1]
                starts[id(by)] = folders[near]
        words = _unwrap(command.words)
        this = Step(words, command, folder)
        if command.onto and not command.output:
            this.output = [(path, starts[id(command.onto)]) for path in command.onto.output]
        if command.fed:
            this.input = (command.input, starts[id(command.fed)])
        found.append(this)
        name = os.path.basename(words[0]) if words else ""
        inner: list[Step] = []
        if name in ("cd", "pushd"):
            to = (_plain(words[1:]) or [home])[0]
            # An unknown folder may be anywhere, not only below this one.
            to = to if to.startswith(UNKNOWN) else os.path.join(folder, to)
            folders[command.group] = to
        elif name == "eval" and depth < 4:
            inner = steps(" ".join(words[1:]), folder, names, depth + 1)
        elif name in SHELLS and depth < 4:
            flag = next((i for i, w in enumerate(words) if re.fullmatch(r"-[a-z]*c", w)), None)
            script = command.stdin if flag is None else "".join(words[flag + 1 : flag + 2])
            inner = steps(script, folder, names, depth + 1)
        for step in inner:
            step.sure = step.sure and this.sure
            if not step.source:
                step.source, step.input = this.source, this.input
            if not step.pipe and not step.output:
                step.pipe, step.output = this.pipe, this.output
        found += inner
    return found


def step_operations(step: Step) -> list[tuple[str, str, str]]:
    """Every ``(mode, path, folder)`` of one command. See ``operations``."""
    found = [(mode, path, step.folder) for mode, path in step.writes]
    here, words = step.folder, step.words
    if not words:
        return found
    if os.path.basename(words[0]) == "git" and words[1:2] == ["-C"] and len(words) > 3:
        here, words = os.path.join(here, words[2]), [words[0], *words[3:]]
    return found + [(mode, path, here) for mode, path in _operations(words)]


def operations(text: str, cwd: str, root: str | None = None) -> list[tuple[str, str, str]]:
    """Every ``(mode, path, folder)`` of ``text``.

    ``mode`` is ``remove``, ``write``, ``append``, ``chmod`` or ``find:<names>``.
    ``folder`` is where a relative path starts: ``cd`` in the command is followed.
    """
    names = {"ROOT/": root, "CLAUDE_PROJECT_DIR": root} if root else {}
    return [found for step in steps(text, cwd, names) for found in step_operations(step)]

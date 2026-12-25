"""Stop a Kory Code agent from working in a scratch copy of a repository.

Kory Code gives a session one checkout and can move the session to another
repository. A copy in a temporary folder skips that: nobody sees its changes,
and no branch or pull request holds them. This applies only in a Kory Code
session, because only Kory Code has the move that the refusal names.
"""

from __future__ import annotations

import glob
import os
import re
import stat
import subprocess

from guard import _braces
from payload import Payload
from shell_commands import UNKNOWN, Step, step_operations, steps

_API = "http://127.0.0.1:$KORY_CODE_RELAY_PORT/api/agent"
ADVICE = (
    "Kory Code agents never work in a scratch copy of a repository, also not to test or read. "
    "Use the approved way instead:\n"
    "- To work in another repository, move this session there and then end your turn: "
    f'`curl -sS -X POST "{_API}/repository" -H "X-Kory-Agent-Session: $KORY_CODE_SESSION_ID" '
    "-H 'Content-Type: application/json' -d '{\"repo\": \"<name>\"}'`. The session continues in a "
    "checkout of that repository.\n"
    "- If the answer is `implementation_started` or `pr_repository_locked`, this session cannot "
    "move. Start one there with `POST /api/agent/sessions` and "
    '`{"ticket": "<id>", "repo": "<name>", "prompt": "<the work>"}`. A child session reports to '
    "its coordinator with `POST /api/agent/report` instead.\n"
    "- To read or compare another version, use `git show <ref>:<path>`, `git diff` or `git grep` "
    "in a checkout, or `gh api` when there is none. To run another version, commit your work and "
    "check that version out here.\n"
    "Temporary folders stay open for notes, logs, patches and caches. There is no bypass, so do "
    "not work around this check."
)
_TEMP = ("/tmp", "/var/tmp", "/private/tmp", "/dev/shm", "/var/folders", "/private/var/folders")
_URL = re.compile(r"[a-z][a-z+]*://|[\w.@-]+:", re.I)
_GLOB = re.compile(r"[*?\[]")
_GIT_VALUES = {"-C", "-c", "--git-dir", "--work-tree", "--namespace", "--exec-path"}
_CLONE_VALUES = {
    *("-b", "--branch", "-o", "--origin", "-u", "--upload-pack", "-c", "--config", "-j", "--jobs"),
    *("--depth", "--reference", "--reference-if-able", "--separate-git-dir", "--template"),
    *("--filter", "--shallow-since", "--shallow-exclude", "--server-option", "--bundle-uri"),
    *("--upstream-remote-name", "--revision"),
}
_CHANGES = {
    *("add", "am", "apply", "checkout", "cherry-pick", "commit", "fetch", "merge", "mv", "pull"),
    *("push", "read-tree", "rebase", "reset", "restore", "revert", "rm", "stash", "switch"),
}
_TARS = {"tar", "gtar", "bsdtar"}
# These pass on what they read, so an archive stays one behind them. Each has the options
# that take a value. A file that one of them is given is read instead.
_GZIP = {"-S", "--suffix", "-b", "--bits", "-p", "--processes", "--blocksize"}
_XZ = {"-T", "--threads", "-M", "--memlimit", "-S", "--suffix", "-F", "--format", "-C", "--check"}
_ZSTD = {"-o", "-D", "-M", "--memory"}
_PV = {
    *("-L", "--rate-limit", "-B", "--buffer-size", "-s", "--size", "-i", "--interval"),
    *("-w", "--width", "-H", "--height", "-N", "--name", "-F", "--format", "-D", "--delay-start"),
    *("-A", "--last-written", "-P", "--pidfile", "-R", "--remote", "-d", "--watchfd"),
}
_FILTERS: dict[str, set[str]] = {
    **dict.fromkeys(("cat", "tee", "bzip2", "bunzip2"), set()),
    **dict.fromkeys(("gzip", "gunzip", "pigz", "unpigz"), _GZIP),
    **dict.fromkeys(("xz", "unxz"), _XZ),
    **dict.fromkeys(("zstd", "unzstd"), _ZSTD),
    "pv": _PV,
}
_COMPRESSORS = set(_FILTERS) - {"cat", "tee", "pv"}
_SUFFIXES = (".gz", ".zz", ".zip", ".bz2", ".xz", ".lzma", ".zst")
# A line of FETCH_HEAD ends in its source, after "branch 'main' of " or the like.
_FETCHED = re.compile(r"^\w+\t[^\t\n]*\t(?:[a-z -]*'.*?' of )?(.+)$", re.M)
_LARGEST = 1 << 20
_STREAM = re.compile(r"/dev/(?:null|tty|std(?:in|out|err)|fd/\d+)")
_STDIN = {"-", "/dev/stdin", "/dev/fd/0"}
_STDOUT = {"/dev/stdout", "/dev/fd/1"}
_ARCHIVE_VALUES = {"--format", "--prefix", "--remote", "--exec", "--add-file", "--add-virtual-file"}
_INIT_VALUES = {
    *("-b", "--initial-branch", "--template", "--separate-git-dir"),
    *("--object-format", "--ref-format"),
}
_RESTORE_VALUES = {"-s", "--source", "--conflict", "--pathspec-from-file"}
_FETCH_VALUES = {
    *("--depth", "--deepen", "-j", "--jobs", "--filter", "--shallow-since", "--shallow-exclude"),
    *("--refmap", "--negotiation-tip", "-o", "--server-option", "--upload-pack"),
    *("-s", "--strategy", "-X", "--strategy-option"),
}


def _within(path: str, folder: str) -> bool:
    return path == folder or path.startswith(folder.rstrip("/") + "/")


def _values(args: list[str], *names: str) -> list[str]:
    """Each value of an option, written ``--name value`` or ``--name=value``."""
    found = [args[i + 1] for i, a in enumerate(args[:-1]) if a in names]
    return found + [a.split("=", 1)[1] for a in args if a.split("=", 1)[0] in names and "=" in a]


def _operands(args: list[str], values: set[str]) -> list[str]:
    found, at = [], 0
    while at < len(args):
        if args[at] == "--":
            return found + args[at + 1 :]
        if args[at] == "-" or not args[at].startswith("-"):
            found.append(args[at])
        at += 2 if args[at] in values else 1
    return found


def _options(args: list[str], values: set[str]) -> list[str]:
    """The options, without the words that are the value of one.

    Git also takes the start of a long name, and short options in one word.
    """
    found, at = [], 0
    letters = "".join(v[1] for v in values if len(v) == 2)
    last = re.compile(rf"-[^-{letters}]*[{letters}]") if letters else None
    while at < len(args) and args[at] != "--":
        word = args[at]
        if word.startswith("-"):
            found.append(word)
        long = len(word) > 3 and any(v.startswith(word) for v in values)
        at += 2 if long or last and last.fullmatch(word) else 1
    return found


def _read(folder: str, name: str) -> str | None:
    """The text of a small file, empty if there is none. None if it cannot be read.

    A named pipe in its place must not stall the hook, so it is opened without waiting.
    """
    try:
        file = os.open(os.path.join(folder, name), os.O_RDONLY | os.O_NONBLOCK)
    except FileNotFoundError:
        return ""
    except OSError:
        return None
    try:
        if not stat.S_ISREG(os.fstat(file).st_mode):
            return None
        with os.fdopen(os.dup(file), "rb") as opened:
            text = opened.read(_LARGEST + 1)
        return None if len(text) > _LARGEST else text.decode("utf-8", "replace")
    except OSError:
        return None
    finally:
        os.close(file)


def _fills(verb: str, args: list[str]) -> bool:
    """Whether this git command writes files into the work tree, not only refs or the index."""
    args = _options(args, _RESTORE_VALUES if verb == "restore" else {"--pathspec-from-file"})

    def has(name: str, letter: str = "") -> bool:
        short = re.compile(rf"-[^-s]*{letter}") if letter else None
        return any(len(a) > 2 and name.startswith(a) or short and short.match(a) for a in args)

    if verb == "reset":
        return has("--hard") or has("--merge") or has("--keep")
    if verb == "restore":
        return has("--worktree", "W") or not has("--staged", "S")
    if verb == "read-tree":
        return any(re.fullmatch(r"-[a-z]*u[a-z]*", a) for a in args)
    return verb in ("checkout", "switch")


def _ask(*args: str) -> subprocess.CompletedProcess[str] | None:
    """What git answers. None if it cannot be asked, which callers take as a real repository."""
    try:
        return subprocess.run(
            ["git", *args], capture_output=True, text=True, errors="replace", timeout=3, check=False
        )
    except (OSError, subprocess.TimeoutExpired):
        return None


class _Places:
    """Which folders are temporary, and which hold a repository copy."""

    def __init__(self, root: str):
        self.root = os.path.realpath(root)
        temp = {*_TEMP, os.environ.get("TMPDIR") or "/tmp"}
        self.temp = {os.path.realpath(folder) for folder in temp}
        self.asking: set[str] = set()  # Repositories can name each other, or themselves.

    def full(self, path: str, folder: str) -> str | None:
        """The real path, up to the part only the shell knows. None if nothing is known."""
        path = os.path.expanduser(path)
        path = path if path.startswith(UNKNOWN) else os.path.join(folder, path)
        if path.startswith(UNKNOWN):
            return None
        head, unknown, _ = path.partition(UNKNOWN)
        return os.path.realpath(os.path.dirname(head) if unknown else head)

    def temporary(self, full: str | None) -> bool:
        """Whether the nearest known folder is a temporary one, not this session's checkout."""
        if full is None:
            return False
        near = max((f for f in self.temp if _within(full, f)), key=len, default="")
        return bool(near) and not (_within(full, self.root) and len(self.root) >= len(near))

    def beside(self, full: str) -> bool:
        """Whether ``full`` is in a checkout next to the session's own. Such a one is real."""
        parent = os.path.dirname(self.root)
        if parent in self.temp or full == parent or not _within(full, parent):
            return False
        name = os.path.relpath(full, parent).split(os.sep)[0]
        return os.path.exists(os.path.join(parent, name, ".git"))

    def scratch(self, full: str | None) -> bool:
        """Whether a repository must not be put here: anywhere but this session's checkout."""
        return full is None or self.temporary(full) or not _within(full, self.root)

    def copy(self, full: str | None) -> str | None:
        """The repository copy that a temporary path is in."""
        if full is None or full in self.asking:
            return None
        self.asking.add(full)
        try:
            return self._copy(full)
        finally:
            self.asking.remove(full)

    def _copy(self, full: str) -> str | None:
        while self.temporary(full) and full not in self.temp:
            git = os.path.join(full, ".git")
            if os.path.isfile(git) or os.path.isfile(os.path.join(git, "HEAD")):
                return full if self._cloned(git) else None
            bare = os.path.isfile(os.path.join(full, "HEAD"))
            if bare and os.path.isdir(os.path.join(full, "objects")):
                return full if self._cloned(full) else None
            if any(os.path.isdir(os.path.join(full, ".agents", d)) for d in ("hooks", "skills")):
                return full
            full = os.path.dirname(full)
        return None

    def _cloned(self, git: str) -> bool:
        """Whether a repository came from a real one. A test makes its own, with no such origin."""
        if os.path.isfile(git):
            text = _read(os.path.dirname(git), ".git") or ""
            pointer = text.partition("gitdir:")[2].strip()
            return not pointer or not self.toy(pointer, os.path.dirname(git), full=True)
        config, head, fetched = (_read(git, name) for name in ("config", "HEAD", "FETCH_HEAD"))
        if config is None or head is None or fetched is None:
            return True
        refs = _ask("--git-dir", git, "for-each-ref", "--count=1", "refs/remotes")
        if refs is None:
            return True
        urls = _FETCHED.findall(fetched)
        # A clone has the branches of its remote. A bare one keeps them as its own.
        cloned = os.path.basename(git) != ".git" or refs.returncode or refs.stdout
        # Git reads its own file, which can name a remote in more than one way.
        file = os.path.join(git, "config")
        told = _ask("config", "-z", "--file", file, "--get-regexp", r"^remote\..*\.(url|fetch)$")
        if told is None or told.returncode > 1:
            return True
        remotes: dict[str, dict[str, list[str]]] = {}
        for pair in told.stdout.split("\0"):
            key, _, value = pair.partition("\n")
            name, _, kind = key.rpartition(".")
            if value:
                remotes.setdefault(name, {"url": [], "fetch": []})[kind].append(value)
        for remote in remotes.values():
            follows = [to for each in remote["fetch"] if (to := each.partition(":")[2])]
            # A clone of one tag or revision has a detached HEAD and follows no branches.
            single = not head.startswith("ref:") and all(
                f.startswith("refs/tags/") for f in follows
            )
            if cloned or single:
                urls += remote["url"]
        return any(not self.toy(url, os.path.dirname(git)) for url in urls)

    def toy(self, source: str, folder: str = "/", full: bool = False) -> bool:
        """Whether ``source`` is a temporary repository that is not itself a copy."""
        source = source[7:] if source.startswith("file://") else source
        if not full and _URL.match(source):
            return False
        path = self.full(source, folder)
        if path is None or not self.temporary(path) or self.beside(path):
            return False
        return self.copy(path) is None

    def holds_source(self, path: str, folder: str) -> bool:
        """Whether ``path`` is a folder with files that a real repository tracks."""
        if UNKNOWN in path or UNKNOWN in folder:
            return False
        full = os.path.join(folder, os.path.expanduser(path))
        for each in glob.glob(full) if _GLOB.search(full) else [full]:
            each = os.path.realpath(each)
            if not os.path.isdir(each) or self.toy(each):
                continue
            listed = _ask("-C", each, "ls-files", "--", ".")
            if listed is None or listed.returncode == 0 and listed.stdout:
                return True
        return False


class _Tar:
    """The parts of a ``tar`` call that matter here."""

    def __init__(self, args: list[str]):
        self.letters, self.file, self.folder = "", "-", "."
        self.members: list[tuple[str, str]] = []  # Each with the ``-C`` that is before it.
        rest, first = list(args), True
        while rest:
            arg = rest.pop(0)
            if arg.startswith("--"):
                name, _, value = arg.partition("=")
                self.letters += {"--extract": "x", "--get": "x", "--create": "c"}.get(name, "")
                self.letters += "O" if name == "--to-stdout" else ""
                if name in ("--file", "--directory", "--exclude"):
                    value = value or (rest.pop(0) if rest else "")
                    self._set({"--file": "f", "--directory": "C"}.get(name, ""), value)
            elif first or arg.startswith("-") and arg != "-":
                bundle = arg.lstrip("-")
                for at, letter in enumerate(bundle):
                    self.letters += letter
                    if letter in "fCTXbI":
                        # ``-fname`` holds its value. In ``xfC`` each value is a later word.
                        inline = bundle[at + 1 :] if arg.startswith("-") else ""
                        self._set(letter, inline or (rest.pop(0) if rest else ""))
                        if inline:
                            break
            else:
                self.members.append((self.folder, arg))
            first = False

    def _set(self, letter: str, value: str) -> None:
        if letter == "f":
            self.file = value
        elif letter == "C":
            value = os.path.expanduser(value)
            self.folder = os.path.join(self.folder, value) if value[:1] != UNKNOWN else value


class _Reading:
    """One command text, read in order."""

    def __init__(self, places: _Places):
        self.places = places
        self.packed: set[object] = set()  # The pipes that carry a repository archive.
        self.archives: set[str] = set()  # The files that hold one.
        # The remotes and URL rewrites of each repository, as (key, value) pairs of its config
        # and of this text. None if git did not answer.
        self.config: dict[str, list[tuple[str, str]] | None] = {}

    def put(self, path: str, folder: str) -> str | None:
        full = self.places.full(path, folder)
        if not self.places.scratch(full):
            return None
        where = full or "a folder this check cannot work out"
        return f"This command would put a copy of a repository in {where}."

    def step(self, step: Step) -> str | None:
        for mode, path, folder in step_operations(step):
            full = self.places.full(path, folder)
            if mode in ("write", "append") and (copy := self.places.copy(full)):
                return f"This command would change files in {copy}, a scratch copy of a repository."
            if mode in ("write", "remove") and full and step.sure:
                self.archives.discard(full)  # Until this command writes one there.
        if not step.words:
            return None
        name, args = os.path.basename(step.words[0]), step.words[1:]
        if step.input[0] and step.source and self.archive(*step.input):
            self.packed.add(step.source)
        if name == "git":
            return self.git(args, step)
        if name == "gh" and args[:2] == ["repo", "clone"]:
            return self.clone(args[2:], step.folder, github=True)
        if name in _TARS:
            return self.tar(_Tar(args), step)
        if name in _FILTERS:
            plain, piped = _operands(args, _FILTERS[name]), step.source in self.packed
            if name == "tee":
                files = [(p, step.folder) for p in (*plain, "/dev/stdout")]
                return self.pack(step, files) if piped else None
            options = _options(args, _FILTERS[name]) if name in _COMPRESSORS else []
            if any(re.match(r"-[a-z\d]*[tl]|--(?:test|list)$", a) for a in options):
                return None  # It only reads.
            into = _values(args, "-o") if name in ("zstd", "unzstd") else []
            reads = piped and (not plain or _STDIN & set(plain))
            held = [p for p in plain if self.archive(p, step.folder)]
            out = any(re.match(r"-[a-z]*c|--(?:stdout|to-stdout)$", a) for a in args)
            if held and name in _COMPRESSORS and not out and not into:
                # ``gzip a.tar`` makes a.tar.gz beside it, and ``gunzip a.tgz`` makes a.tar.
                # Each name it could get counts: they are all in the same folder.
                own = _values(args, "-S", "--suffix")
                own += [a[2:] for a in options if re.match(r"-S.", a)]
                made = [p + end for p in held for end in (*_SUFFIXES, *own)]
                made += [p.removesuffix(end) for p in held for end in own if p.endswith(end)]
                bare = [os.path.splitext(p)[0] for p in held]
                made += [name for b in bare for name in (b, b + ".tar")]
                return self.pack(step, [(p, step.folder) for p in made])
            reads = reads or held
            return self.pack(step, [(p, step.folder) for p in into]) if reads else None
        if name in ("cp", "rsync"):
            return self.copied(name, args, step.folder)
        return None

    def archive(self, path: str, folder: str) -> bool:
        """Whether an earlier command of this text wrote a repository archive to ``path``."""
        return self.places.full(path, folder) in self.archives

    def pack(self, step: Step, files: list[tuple[str, str]] | None = None) -> str | None:
        """An archive goes to ``files``. Without any it goes to standard output."""
        files = files or [("/dev/stdout", "/")]
        named = [f for f in files if f[0] not in _STDOUT]
        if len(named) < len(files):
            redirects = [f for f in step.output if f[0] not in _STDOUT]
            named += redirects
            if step.pipe and not redirects:
                self.packed.add(step.pipe)
        named = [f for f in named if not _STREAM.fullmatch(f[0])]
        self.archives |= {full for path, at in named if (full := self.places.full(path, at))}
        return next((why for path, at in named if (why := self.put(path, at))), None)

    def git(self, args: list[str], step: Step) -> str | None:
        folder, tree, repo = step.folder, "", "."
        config: list[tuple[str, str]] = []
        while args and args[0].startswith("-"):
            name, equals, value = args[0].partition("=")
            taken = 2 if name in _GIT_VALUES and not equals else 1
            value = value if equals else "".join(args[1:2])
            if name == "-C":
                folder = value if value.startswith(UNKNOWN) else os.path.join(folder, value)
            elif name == "--work-tree":
                tree = value
            elif name == "--git-dir":
                repo = value
            elif name == "-c":
                config.append((value.partition("=")[0], value.partition("=")[2]))
            args = args[taken:]
        verb, args = (args[0], args[1:]) if args else ("", [])
        if verb == "clone":
            return self.clone(args, folder)
        if verb == "init" and (
            made := self.places.full("".join(_operands(args, _INIT_VALUES)[:1]) or ".", folder)
        ):
            self.known(made, new=True)
        copy = self.places.copy(self.places.full(repo, folder))
        reads = verb == "stash" and args[:1] in (["list"], ["show"])
        if copy and verb in _CHANGES and not reads:
            return f"`git {verb}` would run in {copy}, a scratch copy of a repository."
        remotes = _values(args, "--remote") if verb == "archive" else []
        if remotes:
            top = self.known(self.places.full(repo, folder) or "")
            if not self.reads_real(top, remotes, config):
                return None
        elif self.places.toy(repo, folder):
            return self.toy(verb, args, repo, folder, config)
        if _fills(verb, args):
            # With only ``--git-dir``, the files go to the configured or the current folder.
            own = self.places.full(".git", folder)
            other = repo != "." and self.places.full(repo, folder) != own
            into = tree or self.worktree(repo, folder, config)
            if tree or other or into:
                return self.put(into or ".", folder)
        if verb == "worktree" and args[:1] in (["add"], ["move"]):
            named = _operands(args[1:], {"-b", "-B", "--reason"})
            at = 1 if args[0] == "move" else 0
            return self.put(named[at], folder) if len(named) > at else None
        if verb == "checkout-index":
            return next(
                (why for v in _values(args, "--prefix") if (why := self.put(v, folder))), None
            )
        if verb == "archive":
            options = args[: args.index("--")] if "--" in args else args
            files, rest = [], list(options)
            while rest:
                word = rest.pop(0)
                if word in ("-o", "--output") and rest:
                    files.append(rest.pop(0))
                elif word in _ARCHIVE_VALUES and rest:
                    rest.pop(0)
                elif into := re.fullmatch(r"(?:-o|--output=)(.+)", word, re.S):
                    files.append(into[1])
            return self.pack(step, [(v, folder) for v in files])
        return None

    def worktree(self, repo: str, folder: str, config: list[tuple[str, str]]) -> str:
        """The folder that ``core.worktree`` names, if it is not the repository's own."""
        if UNKNOWN in folder or UNKNOWN in repo:
            return ""
        at = ("-C", folder, *(("--git-dir", repo) if repo != "." else ()))
        set_here = [value for key, value in config if key.lower() == "core.worktree"]
        told = None if set_here else _ask(*at, "config", "--get", "core.worktree")
        named = set_here[-1] if set_here else told.stdout.strip("\n") if told else ""
        if not named:
            return ""
        where = ("rev-parse", "--absolute-git-dir")
        git = _ask(*at, *where)
        if git is None:
            return UNKNOWN
        # A relative one starts at the git folder. A submodule's own folder is named this way.
        into = os.path.realpath(os.path.join(git.stdout.strip("\n"), named))
        back = _ask("-C", into, *where) if os.path.exists(os.path.join(into, ".git")) else None
        return "" if back and back.stdout == git.stdout else into

    def known(self, at: str, new: bool = False) -> str:
        """The top folder of a repository. Its settings are then in ``config``."""
        top = at
        while not new and top not in ("", "/") and top not in self.config:
            if os.path.exists(os.path.join(top, ".git")):
                break
            top = os.path.dirname(top)
        top = top if top not in ("", "/") else at
        if top not in self.config:
            made = any(os.path.exists(os.path.join(top, name)) for name in (".git", "HEAD"))
            pattern = r"^(remote\..*\.(push)?url|url\..*\.insteadof)$"
            # One that is not made yet has only the settings of the user, not of one above it.
            told = _ask("-C", top if made else "/", "config", "-z", "--get-regexp", pattern)
            if told is None or told.returncode > 1:
                self.config[top] = None
            else:
                pairs = (each.partition("\n") for each in told.stdout.split("\0") if each)
                self.config[top] = [(key, value) for key, _, value in pairs]
        return top

    def reads_real(self, top: str, named: list[str], config: list[tuple[str, str]]) -> bool:
        """Whether one of the remotes of ``top``, or of ``named``, is a real repository."""
        known = self.config[top]
        if known is None:
            return True
        rewrites, urls = [], list(named)
        for key, value in (*known, *config):
            if re.fullmatch(r"url\..*\.insteadof", key, re.I | re.S):
                rewrites.append((key[4:-10], value))
            elif re.fullmatch(r"remote\..*\.(?:push)?url", key, re.I | re.S):
                urls.append(value)
        urls += [
            to + url[len(was) :] for url in urls for to, was in rewrites if url.startswith(was)
        ]
        # Git goes to the top folder first, so a relative path starts there.
        return not all(self.places.toy(url, top) for url in urls)

    def toy(
        self,
        verb: str,
        args: list[str],
        repo: str,
        folder: str,
        config: list[tuple[str, str]],
    ) -> str | None:
        """A repository a test made itself is free to use, until a real one is fetched into it.

        One real remote is enough to refuse. Which one git would read is not worked out.
        """
        if verb not in ("remote", "config", "fetch", "pull"):
            return None
        top = self.known(self.places.full(repo, folder) or "")
        known = self.config[top]
        if verb == "config":
            named = _operands(args, {"--type", "--file", "-f", "--comment", "--value"})
            named = named[1:] if named[:1] == ["set"] else named
            reads = any(re.match(r"--(?:get|list|unset|re(?:move|name)-)|-l$", a) for a in args)
            if len(named) > 1 and not reads and known is not None:
                known.append((named[0], named[1]))
            return None
        if verb == "remote":
            named = _operands(args[1:], {"-t", "-m"})
            sets = args[:1] in (["add"], ["set-url"])
            if sets and len(named) > 1 and known is not None:
                known.append((f"remote.{named[0]}.url", named[1]))
            if args[:1] != ["update"] and not (sets and {"-f", "--fetch"} & set(args)):
                return None
            named = []
        else:
            named = _operands(args, _FETCH_VALUES)
            named = named if "--multiple" in args else named[:1]
        return self.put(repo, folder) if self.reads_real(top, named, config) else None

    def clone(self, args: list[str], folder: str, github: bool = False) -> str | None:
        if github and "--" in args:
            args = [*args[args.index("--") + 1 :], *args[: args.index("--")]]
        named = _operands(args, _CLONE_VALUES)
        if not named or not github and self.places.toy(named[0], folder):
            return None
        base = re.sub(r"\.git$", "", re.split(r"[/:]", named[0].rstrip("/"))[-1])
        return self.put(named[1] if len(named) > 1 else base or ".", folder)

    def tar(self, tar: _Tar, step: Step) -> str | None:
        piped = tar.file in ("-", "/dev/stdin", "/dev/stdout")
        if "x" in tar.letters:
            holds = step.source in self.packed if piped else self.archive(tar.file, step.folder)
            unpacks = holds and "O" not in tar.letters
            return self.put(tar.folder, step.folder) if unpacks else None
        if "c" in tar.letters and not piped and step.sure:
            self.archives.discard(self.places.full(tar.file, step.folder) or "")
        if "c" in tar.letters and any(
            self.places.holds_source(member, os.path.join(step.folder, at))
            for at, member in tar.members
        ):
            return self.pack(step, None if piped else [(tar.file, step.folder)])
        return None

    def copied(self, name: str, args: list[str], folder: str) -> str | None:
        if name == "cp":  # ``-rt dir`` is ``-r -t dir``.
            last = re.compile(r"-[A-Za-z]+t")
            args = [w for a in args for w in ([a[:-1], "-t"] if last.fullmatch(a) else [a])]
        if not any(re.match(r"-[A-Za-z]*[rRa]|--(?:recursive|archive)$", a) for a in args):
            return None
        named = _operands(args, {"-e", "--exclude", "--include", "--filter", "-f"})
        into = _values(args, "-t", "--target-directory") if name == "cp" else []
        if into:
            named = [*(n for n in named if n != into[0]), into[0]]
        full = self.places.full(named[-1], folder) if len(named) > 1 else None
        if self.places.temporary(full) and any(
            self.places.holds_source(source, folder)
            for word in named[:-1]
            for source in _braces(word)
        ):
            return self.put(named[-1], folder)
        return None


def _why(payload: Payload, root: str) -> str | None:
    places = _Places(root)
    cwd = payload.cwd or root
    for edit in payload.edits:
        path = os.path.expanduser(edit.path.replace("file://", "", 1))
        if not edit.removes and (copy := places.copy(places.full(path, cwd))):
            return f"This edit would change {copy}, a scratch copy of a repository."
    command = payload.command
    if not command or command.startswith("*** Begin Patch"):
        return None
    reading = _Reading(places)
    found = (reading.step(step) for step in steps(command, payload.command_cwd or cwd))
    return next((why for why in found if why), None)


def check(payload: Payload, root: str) -> str | None:
    """Why this tool call must not run, or None."""
    if not os.environ.get("KORY_CODE_SESSION_ID"):
        return None
    why = _why(payload, root)
    return f"{why} {ADVICE}" if why else None

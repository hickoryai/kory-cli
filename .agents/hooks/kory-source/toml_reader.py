"""Read a TOML file on Python 3.9, which has no ``tomllib``.

It keeps every table, key and string. Any other value is only checked for its
shape and comes back as a one-item tuple with its text. It also accepts a line
break or a last comma in an inline table, as TOML 1.1 does.

An error gives a line number and never text from the file, because an agent reads
it in the session-start report.
"""

from __future__ import annotations

import re

_SPACE = re.compile(r"[ \t]*")
_LINES = re.compile(r"(?:[ \t\n]|#[^\n]*)*")
_LINE_END = re.compile(r"[ \t]*(?:#[^\n]*)?(?:\n|\Z)")
_KEY = re.compile(r"[A-Za-z0-9_-]+")
_DIGITS = r"\d(?:_?\d)*"
_WHOLE = r"(?:0|[1-9](?:_?\d)*)"
_TIME = r"\d\d:\d\d(?::\d\d(?:\.\d+)?)?"
_OTHER = re.compile(
    rf"(?:true|false|\d{{4}}-\d\d-\d\d(?:[Tt ]{_TIME}(?:[Zz]|[+-]\d\d:\d\d)?)?|{_TIME}"
    r"|0x[0-9A-Fa-f](?:_?[0-9A-Fa-f])*|0o[0-7](?:_?[0-7])*|0b[01](?:_?[01])*"
    rf"|[+-]?(?:inf|nan|{_WHOLE}(?:\.{_DIGITS})?(?:[eE][+-]?{_DIGITS})?))(?![\w.:+-])"
)
_STRINGS = [
    # A longer quote comes first. Up to two more quotes at the end belong to the text.
    (re.compile(r'"""\n?((?:[^\\]|\\.)*?)"""("{0,2})', re.S), True),
    (re.compile(r"'''\n?(.*?)'''('{0,2})", re.S), False),
    (re.compile(r'"(?!"")((?:[^"\\\n]|\\.)*)"()'), True),
    (re.compile(r"'(?!'')([^'\n]*)'()"), False),
]
_ESCAPE = re.compile(r"\\(?:u([0-9A-Fa-f]{4})|U([0-9A-Fa-f]{8})|([ \t]*\n\s*)|(.))", re.S)
_PLAIN = {"b": "\b", "t": "\t", "n": "\n", "f": "\f", "r": "\r", "e": "\x1b", '"': '"', "\\": "\\"}
_DEPTH = 50


class TomlError(ValueError):
    """The text is not TOML."""


class TwiceError(TomlError):
    """The key at ``path`` is defined twice."""

    path: list[str] = []


def _unescape(found: re.Match) -> str:
    short, long, line_break, plain = found.groups()
    if line_break:
        return ""
    if plain:
        if plain not in _PLAIN:
            raise TomlError("an escape is unknown")
        return _PLAIN[plain]
    code = int(short or long, 16)
    if code > 0x10FFFF or 0xD800 <= code < 0xE000:
        raise TomlError("an escape names no character")
    return chr(code)


class _Reader:
    def __init__(self, text: str):
        self.text = text.replace("\r\n", "\n")
        self.at = 0
        self.root: dict = {}
        self.path: list[str] = []  # Of the table that is being read.
        # By ``id``, which is safe because every table stays in the tree.
        self.closed: set[int] = set()  # Inline tables and arrays. Nothing can be added.
        self.headed: set[int] = set()  # Tables that a header or a dotted key made.
        self.lists: set[int] = set()  # Arrays of tables.

    def fail(self, why: str) -> TomlError:
        return TomlError(f"line {self.text.count(chr(10), 0, self.at) + 1}: {why}")

    def twice(self, path: list[str]) -> TwiceError:
        error = TwiceError(str(self.fail("a key is defined twice")))
        error.path = path
        return error

    def skip(self, pattern: re.Pattern) -> None:
        if found := pattern.match(self.text, self.at):
            self.at = found.end()

    def take(self, token: str) -> bool:
        if not self.text.startswith(token, self.at):
            return False
        self.at += len(token)
        return True

    def need(self, token: str) -> None:
        if not self.take(token):
            raise self.fail(f"expected {token}")

    def unescape(self, string: re.Match) -> str:
        def replace(escape: re.Match) -> str:
            try:
                return _unescape(escape)
            except TomlError as error:
                # In a multi-line string this is the line of the escape, not of the quotes.
                self.at = string.start(1) + escape.start()
                raise self.fail(str(error)) from None

        return _ESCAPE.sub(replace, string.group(1))

    def string(self, multiline: bool = True) -> str | None:
        for pattern, escapes in _STRINGS if multiline else _STRINGS[2:]:
            if found := pattern.match(self.text, self.at):
                body = self.unescape(found) if escapes else found.group(1)
                self.at = found.end()
                return body + found.group(2)
        return None

    def keys(self) -> list[str]:
        found = []
        while True:
            self.skip(_SPACE)
            key = self.string(multiline=False)
            if key is None:
                bare = _KEY.match(self.text, self.at)
                if not bare:
                    raise self.fail("expected a key")
                key, self.at = bare.group(), bare.end()
            found.append(key)
            self.skip(_SPACE)
            if not self.take("."):
                return found

    def child(self, table: dict, key: str) -> dict:
        """The table at ``key``, made when it is missing."""
        found = table.setdefault(key, {})
        if id(found) in self.lists:
            found = found[-1]
        if not isinstance(found, dict) or id(found) in self.closed:
            raise self.fail("an inline table or a value cannot be extended")
        return found

    def header(self) -> dict:
        many = self.take("[[")
        if not many:
            self.need("[")
        self.path = self.keys()
        *parents, last = self.path
        self.need("]]" if many else "]")
        table = self.root
        for key in parents:
            table = self.child(table, key)
        if many:
            tables = table.setdefault(last, [])
            if not tables and isinstance(tables, list) and id(tables) not in self.closed:
                self.lists.add(id(tables))
            if id(tables) not in self.lists:
                raise self.twice(self.path)
            tables.append({})
            return tables[-1]
        if id(table.get(last)) in self.lists:
            raise self.twice(self.path)
        table = self.child(table, last)
        if id(table) in self.headed:
            raise self.twice(self.path)
        self.headed.add(id(table))
        return table

    def pair(self, table: dict, depth: int) -> None:
        outer, keys = self.path, self.keys()
        *parents, last = keys
        self.need("=")
        made = []
        for at, key in enumerate(parents, 1):
            new = key not in table
            if id(table.get(key)) in self.lists or (not new and id(table[key]) in self.headed):
                raise self.twice(outer + keys[:at])
            table = self.child(table, key)
            made.append(table)
        self.path = outer + keys
        if last in table:
            raise self.twice(self.path)
        table[last] = self.value(depth)
        self.path = outer
        self.dotted.extend(made)

    def value(self, depth: int) -> object:
        if depth > _DEPTH:
            raise self.fail("it is nested too deeply")
        self.skip(_SPACE)
        text = self.string()
        if text is not None:
            return text
        if self.take("["):
            items: list = []
            self.skip(_LINES)
            while not self.take("]"):
                items.append(self.value(depth + 1))
                self.skip(_LINES)
                if not self.take(","):
                    self.need("]")
                    break
                self.skip(_LINES)
            self.closed.add(id(items))
            return items
        if self.take("{"):
            table: dict = {}
            outer, self.dotted = self.dotted, []
            self.skip(_LINES)
            while not self.take("}"):
                self.pair(table, depth + 1)
                self.skip(_LINES)
                if not self.take(","):
                    self.need("}")
                    break
                self.skip(_LINES)
            self.closed |= {id(table), *map(id, self.dotted)}
            self.dotted = outer
            return table
        found = _OTHER.match(self.text, self.at)
        if not found:
            raise self.fail("expected a value")
        self.at = found.end()
        return (found.group(),)

    def read(self) -> dict:
        table = self.root
        self.dotted: list[dict] = []
        self.skip(_LINES)
        while self.at < len(self.text):
            if self.text[self.at] == "[":
                # A dotted key's tables are complete once its own table ends.
                self.headed |= set(map(id, self.dotted))
                self.dotted = []
                table = self.header()
            else:
                self.pair(table, 0)
            end = _LINE_END.match(self.text, self.at)
            if not end:
                raise self.fail("expected the end of the line")
            self.at = end.end()
            self.skip(_LINES)
        return self.root


def loads(text: str) -> dict:
    return _Reader(text).read()

#!/usr/bin/env python3
"""Reject model versions in the places that choose a model automatically.

A default names a model (`claude/opus`, `*terra*`); a version (`claude-opus-4-6`)
strands its users at the next release. Explicit pins stay supported: `pinned_versions`,
`--model`, a parameter, or a configured variable.

Runs on every tracked file (CI) or, with --staged, on the staged content of the files
being committed (.githooks/pre-commit). Standard library only.
"""

import argparse
import ast
import re
import subprocess
import sys
from pathlib import PurePosixPath

VERSION = (
    r"(?<![A-Za-z0-9])(?:"
    r"(?:claude|opus|sonnet|haiku|fable|gpt|grok|gemini|kimi|glm|llama|qwen|deepseek|mistral)"
    r"(?:-[a-z]+)*[-.]?v?\d[\w.-]*"
    r"|o[1-9](?:-(?:mini|pro))?(?![\w.-]))"
)
VERSIONED = re.compile(VERSION, re.I)
SHELL_DEFAULT = re.compile(rf"(?<![-\w])\w*MODEL\w*\s*:?[-=]+[^\s;]*?({VERSION})", re.I)
JUST_DEFAULT = re.compile(rf"(?<![-\w])\w*MODEL\w*\s*:?=\s*[\"']({VERSION})", re.I)
FALLBACK = re.compile(rf"\|\|\s*[\"'][^\"']*?({VERSION})", re.I)
YAML_KEY = re.compile(r"^(\s*(?:-\s+)*)[\"']?([\w.-]+)[\"']?\s*:(?:\s+(.*)|$)")
FLOW_DEFAULT = re.compile(
    rf"[{{,]\s*[\"']?(?:\w*MODEL|DEFAULT)[\"']?\s*:\s*[^,}}]*?({VERSION})", re.I
)
MODEL_KEY = re.compile(r"(?:^|[_-])model(?:$|[_-](?:id|name)$)|^default$", re.I)
RUST_DEFAULTS = [
    re.compile(pattern)
    for pattern in (
        r"\b(?:const|static)\s+\w*(?:MODEL|DEFAULT)\w*\s*:[^=;]*=([^;]*);",
        r"\bunwrap_or(?:_else)?\(((?:[^\"()]|\([^()]*\))*\"[^\"]*\")",
        r"\bdefault_value(?:_t)?\s*=\s*(\"[^\"]*\")",
        r"\bmodel(?:_id|_name)?\s*:\s*(?:Some\()?(\"[^\"]*\")",
        r"\bfn\s+default\w*\([^)]*\)[^{;]*\{([^}]*)\}",
    )
]
RUST_TEST_MODULE = re.compile(
    r"^([ \t]*)#\[cfg\(test\)\]\n(?:[ \t]*#\[.*\]\n)*[ \t]*(?:pub(?:\([^)]*\))? )?mod \w+ \{"
    r".*?^\1\}",
    re.M | re.S,
)
ROUTER_EXAMPLES = "crates/kory-router/examples/"
RUST_ROOTS = (
    "crates/kory-router/src/",
    "crates/goose-cli/src/",
    "crates/goose/src/providers/router_acp.rs",
)
AUTOMATION_ROOTS = (".github/", "scripts/", "workflow_recipes/", "crates/kory-router/scripts/")


def without_comment(line: str) -> str:
    return re.sub(r"(?:^|\s)#.*$", "", line)


def scan_lines(text: str, patterns: list[re.Pattern]):
    for number, line in enumerate(text.splitlines(), 1):
        for pattern in patterns:
            if match := pattern.search(without_comment(line)):
                yield number, match[1]
                break


def scan_yaml(text: str):
    """Values of model keys and `default:` keys, including values continued on deeper lines."""
    yield from scan_lines(text, [SHELL_DEFAULT, FALLBACK, FLOW_DEFAULT])
    value_indent = None
    may_nest = False
    for number, raw in enumerate(text.splitlines(), 1):
        line = without_comment(raw)
        if not line.strip():
            continue
        indent = len(line) - len(line.lstrip())
        key = YAML_KEY.match(line)
        nested_mapping = may_nest and key
        if value_indent is not None and indent > value_indent and not nested_mapping:
            value = line
        else:
            value_indent = None
            if not key or not MODEL_KEY.search(key[2]):
                continue
            value_indent, value = len(key[1]), key[3] or ""
            may_nest = not value
        if match := VERSIONED.search(value):
            yield number, match[0]


def scan_router_example(text: str):
    """Every value except explicit pins (`pinned_versions`) and per-version `models` settings."""
    pin_indent = None
    for number, raw in enumerate(text.splitlines(), 1):
        line = without_comment(raw)
        if not line.strip():
            continue
        indent = len(line) - len(line.lstrip())
        if pin_indent is not None:
            if indent > pin_indent or (indent == pin_indent and line.lstrip().startswith("- ")):
                continue
            pin_indent = None
        key = YAML_KEY.match(line)
        if key and key[2] in ("pinned_versions", "models"):
            pin_indent = len(key[1])
        elif match := VERSIONED.search(line):
            yield number, match[0]


def scan_python(text: str):
    """Module constants, parameter defaults, `default=` arguments and environment fallbacks."""
    tree = ast.parse(text)
    defaults = []
    for statement in tree.body:
        if isinstance(statement, (ast.Assign, ast.AnnAssign)) and statement.value:
            defaults.append(statement.value)
    for node in ast.walk(tree):
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.Lambda)):
            defaults += [d for d in node.args.defaults + node.args.kw_defaults if d]
        elif isinstance(node, ast.Call):
            defaults += [k.value for k in node.keywords if k.arg == "default"]
            name = getattr(node.func, "attr", getattr(node.func, "id", ""))
            if name in ("get", "getenv", "setdefault"):
                defaults += node.args[1:2]
    for default in defaults:
        for node in ast.walk(default):
            if isinstance(node, ast.Constant) and isinstance(node.value, str):
                if match := VERSIONED.search(node.value):
                    yield node.lineno, match[0]


def scan_rust(text: str):
    def blank(match: re.Match) -> str:
        return "\n" * match[0].count("\n")

    code = RUST_TEST_MODULE.sub(blank, text)
    code = re.sub(r"^\s*//.*$", "", code, flags=re.M)
    for pattern in RUST_DEFAULTS:
        for default in pattern.finditer(code):
            for literal in re.finditer(r'"[^"]*"', default[1]):
                if match := VERSIONED.search(literal[0]):
                    offset = default.start(1) + literal.start() + match.start()
                    yield code.count("\n", 0, offset) + 1, match[0]


def scanner(name: str):
    path = PurePosixPath(name)
    in_tests = "tests" in path.parts or path.name in ("tests.rs", "conftest.py")
    if name.startswith(ROUTER_EXAMPLES) and path.suffix in (".yaml", ".yml"):
        return scan_router_example
    if path.suffix == ".rs":
        return scan_rust if name.startswith(RUST_ROOTS) and not in_tests else None
    if len(path.parts) > 1 and not name.startswith(AUTOMATION_ROOTS):
        return None
    if path.suffix in (".yaml", ".yml"):
        return scan_yaml
    if path.suffix in (".sh", ".bash"):
        return lambda text: scan_lines(text, [SHELL_DEFAULT])
    if path.name == "Justfile":
        return lambda text: scan_lines(text, [SHELL_DEFAULT, JUST_DEFAULT])
    if path.suffix == ".py" and name.startswith((".github/", "workflow_recipes/")):
        return None if in_tests or path.name.startswith("test_") else scan_python
    return None


def check(name: str, text: str) -> list[tuple[int, str]]:
    scan = scanner(name)
    return sorted(set(scan(text))) if scan else []


def git(*args: str) -> str:
    return subprocess.run(
        ["git", *args], check=True, stdout=subprocess.PIPE, encoding="utf-8", errors="replace"
    ).stdout


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--staged", action="store_true", help="check only what is being committed")
    staged = parser.parse_args().staged
    listing = (
        ("diff", "--cached", "--name-only", "--no-renames", "--diff-filter=ACMT", "-z")
        if staged
        else ("ls-files", "-z", ":/")
    )
    root = git("rev-parse", "--show-toplevel").rstrip("\n")
    failed = False
    for name in filter(None, git("-C", root, *listing).split("\0")):
        if not scanner(name):
            continue
        if staged:
            text = git("show", f":{name}")
        else:
            try:
                with open(f"{root}/{name}", encoding="utf-8", errors="replace") as file:
                    text = file.read()
            except FileNotFoundError:
                continue
        for line, version in check(name, text):
            failed = True
            print(f"{name}:{line}: default pins model version '{version}'", file=sys.stderr)
    if failed:
        print(
            "\nName the model instead (claude/opus, grok/grok, *terra*); in workflows and scripts "
            "that need a\nprovider wire id, use .github/scripts/resolve-model-family.py. To pin a "
            "version on purpose, use\npinned_versions, --model, or a configured variable. "
            "See crates/kory-router/AGENTS.md.",
            file=sys.stderr,
        )
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())

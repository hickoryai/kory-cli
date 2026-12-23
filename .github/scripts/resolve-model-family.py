#!/usr/bin/env python3
"""Print the newest wire id of a model family found in a model list.

    resolve-model-family.py claude-opus crates/kory-router/data/providers/claude.yaml

The list is a custom provider file (JSON, `models[].name`) or a router provider
catalog (YAML, `id:` entries). Standard library only, no network, no credentials.
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

CATALOG_ID = re.compile(r"^\s+(?:-\s+)?id:\s*[\"']?([^\s\"'#]+)", re.M)
RELEASE_DATE = re.compile(r"[-.](\d{8})$")


def model_ids(path: Path) -> list[str]:
    text = path.read_text()
    if path.suffix == ".json":
        return [model["name"] for model in json.loads(text)["models"]]
    return CATALOG_ID.findall(text)


def rank(family: str, model_id: str) -> tuple | None:
    """Order ids by version, preferring the undated id of a version; None if not in the family."""
    dated = RELEASE_DATE.search(model_id)
    base = model_id[: dated.start()] if dated else model_id
    version = re.fullmatch(re.escape(family) + r"-(\d+(?:[-.]\d+)*)", base)
    if not version:
        return None
    components = tuple(int(part) for part in re.split(r"[-.]", version[1]))
    return components, dated is None, dated[1] if dated else ""


def resolve(family: str, ids: list[str]) -> str:
    members = [model_id for model_id in ids if rank(family, model_id)]
    if not members:
        raise LookupError(f"no version of model family '{family}' in the model list")
    return max(members, key=lambda model_id: rank(family, model_id))


def main() -> int:
    if len(sys.argv) != 3:
        print("usage: resolve-model-family.py FAMILY MODEL_LIST", file=sys.stderr)
        return 2
    family, model_list = sys.argv[1], Path(sys.argv[2])
    try:
        print(resolve(family, model_ids(model_list)))
    except LookupError as error:
        print(f"{model_list}: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())

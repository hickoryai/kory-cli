import importlib.util
import json
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[3]
SCRIPT = REPO / ".github/scripts/resolve-model-family.py"
CATALOG = REPO / "crates/kory-router/data/providers/claude.yaml"
spec = importlib.util.spec_from_file_location("resolve_model_family", SCRIPT)
resolver = importlib.util.module_from_spec(spec)
spec.loader.exec_module(resolver)

CATALOG_FIXTURE = """\
provider: claude
models:
  opus:
  - version: 4.9
    id: claude-opus-4-9
  # - version: 9
  #   id: claude-opus-9
  sonnet:
  - version: 7
    id: claude-sonnet-7
"""


class ResolveModelFamily(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)

    def run_script(self, family, name, text):
        path = self.directory / name
        path.write_text(text)
        return subprocess.run(
            [sys.executable, SCRIPT, family, path], capture_output=True, text=True
        )

    def test_picks_the_newest_version_by_component(self):
        ids = ["claude-opus-4-9", "claude-opus-4-10", "claude-opus-4", "claude-opus-4-2"]
        self.assertEqual(resolver.resolve("claude-opus", ids), "claude-opus-4-10")
        self.assertEqual(resolver.resolve("claude-opus", ids + ["claude-opus-5"]), "claude-opus-5")

    def test_ignores_other_families_and_variants(self):
        ids = ["claude-opus-4-6", "claude-sonnet-9", "claude-opus-9-preview", "x-claude-opus-9"]
        self.assertEqual(resolver.resolve("claude-opus", ids), "claude-opus-4-6")

    def test_a_release_date_is_not_a_version_component(self):
        ids = ["claude-sonnet-4-20250514", "claude-sonnet-4-5-20250929"]
        self.assertEqual(resolver.resolve("claude-sonnet", ids), "claude-sonnet-4-5-20250929")
        self.assertEqual(
            resolver.resolve("claude-sonnet", ids + ["claude-sonnet-4-5"]), "claude-sonnet-4-5"
        )

    def test_a_newer_listed_version_moves_the_result(self):
        before = self.run_script("claude-opus", "claude.yaml", CATALOG_FIXTURE)
        self.assertEqual(before.stdout, "claude-opus-4-9\n")
        upgraded = CATALOG_FIXTURE.replace(
            "  opus:\n", "  opus:\n  - version: 5.1\n    id: claude-opus-5-1\n"
        )
        after = self.run_script("claude-opus", "claude.yaml", upgraded)
        self.assertEqual(after.stdout, "claude-opus-5-1\n")

    def test_reads_a_custom_provider_file(self):
        models = [{"name": "claude-opus-4-6"}, {"name": "claude-sonnet-4-6"}]
        result = self.run_script("claude-opus", "proxy.json", json.dumps({"models": models}))
        self.assertEqual(result.stdout, "claude-opus-4-6\n")

    def test_an_unknown_family_fails_without_output(self):
        result = self.run_script("claude-nova", "claude.yaml", CATALOG_FIXTURE)
        self.assertEqual((result.returncode, result.stdout), (1, ""))
        self.assertIn("claude-nova", result.stderr)

    def test_every_workflow_and_script_family_resolves_from_its_real_list(self):
        callers = 0
        for workflow in (REPO / ".github/workflows").glob("*.yml"):
            text = workflow.read_text()
            if "uses: ./.github/workflows/resolve-model.yml" not in text:
                continue
            callers += 1
            family = re.search(r"^      family: (\S+)$", text, re.M)[1]
            listed = re.search(r"^      model_list: (\S+)$", text, re.M)
            path = REPO / listed[1] if listed else CATALOG
            self.assertTrue(resolver.resolve(family, resolver.model_ids(path)), workflow.name)
        self.assertEqual(callers, 6)
        scripts = 0
        for script in (REPO / "scripts").glob("test_*.sh"):
            for family, path in re.findall(
                r"resolve-model-family\.py (\S+) ([^\s)]+)", script.read_text()
            ):
                scripts += 1
                self.assertTrue(resolver.resolve(family, resolver.model_ids(REPO / path)))
        self.assertEqual(scripts, 4)


if __name__ == "__main__":
    unittest.main()

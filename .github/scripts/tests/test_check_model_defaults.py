import importlib.util
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[3]
SCRIPT = REPO / ".github/scripts/check-model-defaults.py"
spec = importlib.util.spec_from_file_location("check_model_defaults", SCRIPT)
checker = importlib.util.module_from_spec(spec)
spec.loader.exec_module(checker)

WORKFLOW = ".github/workflows/review.yml"
RECIPE = "workflow_recipes/nightly/recipe.yaml"
DRIVER = "workflow_recipes/nightly/nightly.py"
SHELL = "scripts/test_mcp.sh"
EXAMPLE = "crates/kory-router/examples/router-full.yaml"
RUST = "crates/kory-router/src/config.rs"

REJECTED = [
    (WORKFLOW, "env:\n  GOOSE_MODEL: ${{ vars.GOOSE_MODEL || 'claude-opus-4-6' }}\n", 2),
    (WORKFLOW, "env:\n  GOOSE_MODEL: claude-sonnet-4-5-20250929\n", 2),
    (WORKFLOW, "env:\n  GOOSE_MODEL: >-\n    ${{ vars.M ||\n    'gpt-6.2-sol' }}\n", 4),
    (WORKFLOW, "env: { GOOSE_MODEL: gpt-4o }\n", 1),
    (WORKFLOW, "with:\n  reviewer: ${{ vars.R || 'grok-4.7' }}\n", 2),
    (WORKFLOW, "run: |\n  export GOOSE_MODEL=claude-opus-4-6\n", 2),
    (WORKFLOW, "inputs:\n  model:\n    default: 'claude-opus-4-6'\n", 3),
    (".github/recipes/review.yaml", "settings:\n  goose_model: claude-opus-4-6\n", 2),
    (RECIPE, "parameters:\n  - key: reviewer\n    default: grok@seat/grok-4.7\n", 3),
    (DRIVER, 'REVIEWER = "grok@seat/grok-4.7"\n', 1),
    (DRIVER, 'parser.add_argument("--model", default="claude-opus-4-6")\n', 1),
    (DRIVER, 'def run(model="kimi-k2"):\n    pass\n', 1),
    (DRIVER, 'import os\nM = f(os.environ.get("M", "claude-opus-4-6"))\n', 2),
    (DRIVER, 'import os\nos.environ.setdefault("M", "claude-opus-4-6")\n', 2),
    (SHELL, 'export GOOSE_MODEL="${GOOSE_MODEL:-claude-haiku-4-5}"\n', 1),
    (SHELL, 'TEST_MODEL=${GOOSE_MODEL:-"anthropic/claude-haiku-4-5"}\n', 1),
    (SHELL, ": ${GOOSE_MODEL:=claude-haiku-4-5}\n", 1),
    ("Justfile", 'model := "claude-opus-4-6"\n', 1),
    (EXAMPLE, 'skill_routing:\n  - candidates: ["*opus*", "*gpt-5.6-terra*"]\n', 2),
    (EXAMPLE, "planner:\n  pool:\n    - claude/claude-opus-5-5\n", 3),
    (RUST, 'const DEFAULT_MODEL: &str = "claude-opus-4-6";\n', 1),
    (RUST, 'let m = env.unwrap_or_else(|| "gpt-5.5".to_string());\n', 1),
    (RUST, 'let m = name.unwrap_or("claude/claude-opus-5-5");\n', 1),
    (RUST, '#[arg(long, default_value = "grok-4.7")]\n', 1),
    (RUST, 'Route {\n    model: "gpt-6.2-sol".into(),\n}\n', 2),
    (RUST, 'fn default_reviewer() -> String {\n    "grok-4.7".into()\n}\n', 2),
]

ACCEPTED = [
    (WORKFLOW, "env:\n  GOOSE_MODEL: ${{ vars.GOOSE_MODEL || needs.resolve-model.outputs.model }}\n"),
    (WORKFLOW, "with:\n  family: claude-opus\n"),
    (WORKFLOW, "run: kory review --model claude/claude-opus-5-5\n"),
    (WORKFLOW, "# GOOSE_MODEL: claude-opus-4-6\n"),
    (WORKFLOW, "inputs:\n  model:\n    description: 'e.g. claude-opus-4-6'\n"),
    (WORKFLOW, "with:\n  node-version: '22'\n  default: 10\n"),
    (RECIPE, "parameters:\n  - key: judge\n    default: claude@22e7810507d5403e/opus\n"),
    (RECIPE, "parameters:\n  - key: reviewer\n    default: grok@59aa6fc18f3f4b92/grok\n"),
    (DRIVER, 'JUDGE = "claude@22e7810507d5403e/opus"\n'),
    ("workflow_recipes/nightly/tests/test_nightly.py", 'PIN = "grok@local/grok-4.7"\n'),
    (SHELL, "kory run --model claude-opus-4-6\nkory run --model=claude-opus-4-6\n"),
    (SHELL, 'GOOSE_MODEL="$model"\n'),
    (EXAMPLE, 'skill_routing:\n  - candidates: ["*opus*", "*terra*"]\n'),
    (EXAMPLE, "pinned_versions:\n  claude/claude-opus-5-5: default\nagents: []\n"),
    (EXAMPLE, "agents:\n  - name: codex\n    models:\n    - id: gpt-6.1-sol\n"),
    (RUST, 'if id == "gpt-5.5" { quirk() }\n'),
    (RUST, '/// `["*gpt-5.5*"]`\nconst DEFAULT_MODEL: &str = "opus";\n'),
    (RUST, '#[cfg(test)]\nmod tests {\n    const MODEL: &str = "gpt-5.5";\n}\n'),
    ("crates/kory-router/tests/protocol.rs", 'const MODEL: &str = "gpt-5.5";\n'),
    ("crates/kory-router/data/providers/grok.yaml", "models:\n  grok:\n  - id: grok-4.7\n"),
    ("oidc-proxy/anthropic-oidc-proxy.json", '{"models": [{"name": "claude-opus-4-6"}]}\n'),
]


class CheckModelDefaults(unittest.TestCase):
    def test_rejects_a_version_in_every_default_position(self):
        for name, text, line in REJECTED:
            with self.subTest(name=name, text=text):
                self.assertEqual([found for found, _ in checker.check(name, text)], [line])

    def test_accepts_names_explicit_pins_and_metadata(self):
        for name, text in ACCEPTED:
            with self.subTest(name=name, text=text):
                self.assertEqual(checker.check(name, text), [])

    def test_code_after_a_rust_test_module_is_still_checked(self):
        text = "#[cfg(test)]\npub(crate) mod tests {\n    fn a() {}\n}\n"
        text += 'const DEFAULT_MODEL: &str = "grok-4.7";\n'
        self.assertEqual(checker.check(RUST, text), [(5, "grok-4.7")])


class GitHook(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.repo = Path(directory.name)
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        self.env |= {"GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"}
        for name in (
            ".githooks/pre-commit",
            ".github/scripts/check-model-defaults.py",
            "scripts/install-git-hooks.sh",
        ):
            (self.repo / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(REPO / name, self.repo / name)
        self.git("init", "-q")
        self.git("config", "user.name", "Test")
        self.git("config", "user.email", "test@example.com")

    def run_in_repo(self, *command):
        return subprocess.run(
            command, cwd=self.repo, env=self.env, capture_output=True, text=True
        )

    def git(self, *args):
        result = self.run_in_repo("git", *args)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def install(self):
        return self.run_in_repo("scripts/install-git-hooks.sh")

    def commit(self, text):
        path = self.repo / SHELL
        path.write_text(text)
        self.git("add", "-A")
        return self.run_in_repo("git", "commit", "-qm", "change")

    def test_an_installed_hook_blocks_a_version_and_allows_a_name(self):
        self.assertEqual(self.install().returncode, 0)
        self.assertEqual(self.install().returncode, 0, "installing twice is harmless")
        blocked = self.commit("GOOSE_MODEL=claude-opus-4-6\n")
        self.assertNotEqual(blocked.returncode, 0)
        self.assertIn(f"{SHELL}:1", blocked.stderr)
        self.assertNotEqual(self.run_in_repo("git", "rev-parse", "HEAD").returncode, 0)
        allowed = self.commit("GOOSE_MODEL=$1\nkory run --model claude-opus-4-6\n")
        self.assertEqual(allowed.returncode, 0, allowed.stderr)

    def test_the_hook_reads_staged_content_not_the_working_tree(self):
        self.install()
        (self.repo / SHELL).write_text("GOOSE_MODEL=claude-opus-4-6\n")
        self.git("add", "-A")
        (self.repo / SHELL).write_text("GOOSE_MODEL=$1\n")
        self.assertNotEqual(self.run_in_repo("git", "commit", "-qm", "x").returncode, 0)

    def test_the_installer_keeps_existing_hooks(self):
        self.git("config", "core.hooksPath", "elsewhere")
        self.assertNotEqual(self.install().returncode, 0)
        self.assertEqual(self.git("config", "core.hooksPath"), "elsewhere\n")
        self.git("config", "--unset", "core.hooksPath")
        active = self.repo / ".git/hooks/pre-push"
        active.parent.mkdir(exist_ok=True)
        active.write_text("#!/bin/sh\n")
        active.chmod(0o755)
        self.assertNotEqual(self.install().returncode, 0)


if __name__ == "__main__":
    unittest.main()

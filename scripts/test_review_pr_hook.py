"""The review-pr hook gates ticket branches and leaves other branches open.

Run: python3 -m unittest discover -s scripts -p test_review_pr_hook.py
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HOOK = Path(__file__).resolve().parent / "review_pr_hook.py"
INSTALLED_PACK = next(
    (
        path.resolve()
        for path in (Path("~/.agents/skills/review-pr").expanduser(), Path("~/.claude/skills/review-pr").expanduser())
        if (path / "hooks" / "entry.py").is_file()
    ),
    None,
)
NEUTRAL = (".agents", "skills")
LEGACY = (".claude", "skills")
TICKET = "HAI-1-feature"
OTHER = "feature-cleanup"


def git(repo: Path, *args: str) -> str:
    result = subprocess.run(["git", "-C", str(repo), *args], capture_output=True, text=True, check=True)
    return result.stdout.strip()


class ReviewPrHookTests(unittest.TestCase):
    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.tmp = Path(temp.name)
        self.repo = self.tmp / "repo"
        self.repo.mkdir()
        git(self.repo, "init", "-q", "-b", "main")
        git(self.repo, "config", "user.email", "dev@example.com")
        git(self.repo, "config", "user.name", "Dev")
        (self.repo / "file.txt").write_text("one\n")
        git(self.repo, "add", "file.txt")
        git(self.repo, "commit", "-q", "-m", "init")
        self.empty_home = self.tmp / "empty-home"
        self.empty_home.mkdir()

    def run_hook(self, home: Path, command: str, skills_dir: Path | None = None) -> subprocess.CompletedProcess[str]:
        payload = {"tool_name": "Bash", "tool_input": {"command": command}, "cwd": str(self.repo)}
        env = {key: value for key, value in os.environ.items() if key != "KORY_SKILLS_DIR"}
        env["HOME"] = str(home)
        if skills_dir is not None:
            env["KORY_SKILLS_DIR"] = str(skills_dir)
        return subprocess.run(
            [sys.executable, str(HOOK)],
            input=json.dumps(payload),
            capture_output=True,
            text=True,
            cwd=self.repo,
            env=env,
            check=False,
        )

    def home_with_pack(self, layout: tuple[str, str]) -> Path:
        if INSTALLED_PACK is None:
            self.skipTest("review-pr pack is not installed")
        home = self.tmp / f"home{layout[0]}"
        skills = home.joinpath(*layout)
        skills.mkdir(parents=True)
        (skills / "review-pr").symlink_to(INSTALLED_PACK)
        return home

    def stub_pack(self, skills: Path, name: str) -> None:
        hooks = skills / "review-pr" / "hooks"
        hooks.mkdir(parents=True)
        (hooks / "entry.py").write_text(f"print({name!r})\n")

    def test_neutral_pack_is_found_before_legacy(self) -> None:
        home = self.tmp / "stub-home"
        self.stub_pack(home.joinpath(*LEGACY), "legacy")
        self.assertEqual(self.run_hook(home, "git status").stdout.strip(), "legacy")
        self.stub_pack(home.joinpath(*NEUTRAL), "neutral")
        self.assertEqual(self.run_hook(home, "git status").stdout.strip(), "neutral")
        skills_dir = self.tmp / "kory-skills"
        self.stub_pack(skills_dir, "kory-skills-dir")
        self.assertEqual(self.run_hook(home, "git status", skills_dir).stdout.strip(), "kory-skills-dir")

    def test_missing_pack_refuses_ticket_branch_and_names_install_path(self) -> None:
        git(self.repo, "checkout", "-q", "-b", TICKET)
        push = self.run_hook(self.empty_home, "git push -u origin HEAD")
        self.assertEqual(push.returncode, 2)
        self.assertIn("~/.agents/skills/review-pr", push.stderr)
        self.assertEqual(json.loads(push.stdout)["decision"], "deny")
        create = self.run_hook(self.empty_home, "gh pr create --draft --body-file body.md")
        self.assertEqual(create.returncode, 2)
        self.assertEqual(self.run_hook(self.empty_home, "git status").returncode, 0)

    def test_missing_pack_leaves_other_branches_open(self) -> None:
        git(self.repo, "checkout", "-q", "-b", OTHER)
        self.assertEqual(self.run_hook(self.empty_home, "git push -u origin HEAD").returncode, 0)
        self.assertEqual(self.run_hook(self.empty_home, "gh pr create --draft --body x").returncode, 0)

    def test_missing_pack_refuses_when_branch_cannot_be_read(self) -> None:
        not_a_repo = self.tmp / "not-a-repo"
        not_a_repo.mkdir()
        self.repo = not_a_repo
        self.assertEqual(self.run_hook(self.empty_home, "git push -u origin HEAD").returncode, 2)
        self.assertEqual(self.run_hook(self.empty_home, "gh pr create --draft --body x").returncode, 2)
        self.assertEqual(self.run_hook(self.empty_home, "git status").returncode, 0)

    def test_missing_pack_gates_only_real_push_and_pr_create(self) -> None:
        git(self.repo, "checkout", "-q", "-b", TICKET)
        for command in (
            "git stash push",
            'git commit -m "do not push"',
            "echo digit push",
            "echo through the pr we create",
            "gh pr view --json body",
        ):
            with self.subTest(command=command):
                self.assertEqual(self.run_hook(self.empty_home, command).returncode, 0)
        for command in (
            "cd /tmp && git push",
            "git -C . push origin HEAD",
            "GIT_TRACE=1 git push",
            "git status\ngit push",
            "bash -c 'git push'",
            "gh pr create --draft --body-file body.md",
            "git push 'unterminated",
        ):
            with self.subTest(command=command):
                self.assertEqual(self.run_hook(self.empty_home, command).returncode, 2)

    def test_broken_pack_fails_closed_only_on_ticket_branch(self) -> None:
        home = self.tmp / "broken-home"
        hooks = home.joinpath(*NEUTRAL, "review-pr", "hooks")
        hooks.mkdir(parents=True)
        (hooks / "entry.py").write_text("raise RuntimeError('boom')\n")
        git(self.repo, "checkout", "-q", "-b", TICKET)
        refused = self.run_hook(home, "git push")
        self.assertEqual(refused.returncode, 2)
        self.assertIn("boom", refused.stderr)
        git(self.repo, "checkout", "-q", "-b", OTHER)
        self.assertEqual(self.run_hook(home, "git push").returncode, 0)

    def test_installed_pack_gates_ticket_branch_on_the_record(self) -> None:
        git(self.repo, "checkout", "-q", "-b", TICKET)
        for layout in (NEUTRAL, LEGACY):
            with self.subTest(layout=layout[0]):
                self.assert_gated_on_the_record(self.home_with_pack(layout))

    def assert_gated_on_the_record(self, home: Path) -> None:
        for stale in (self.repo / ".git" / "hickory-author-self-review").glob("*.json"):
            stale.unlink()
        refused = self.run_hook(home, f"git push -u origin {TICKET}")
        self.assertEqual(refused.returncode, 2)
        self.assertIn("BLOCKED by review-pr", refused.stderr)

        head = git(self.repo, "rev-parse", "HEAD")
        body = f"**Author self-review**\nRole: self-review\nHead `{head}`\n\nNo findings.\n---\nModel: test-model\n"
        record = subprocess.run(
            [str(INSTALLED_PACK / "scripts" / "record-author-self-review")],
            input=body,
            capture_output=True,
            text=True,
            cwd=self.repo,
            check=False,
        )
        self.assertEqual(record.returncode, 0, record.stderr)
        allowed = self.run_hook(home, f"git push -u origin {TICKET}")
        self.assertEqual(allowed.returncode, 0, allowed.stderr)

        pr_body = self.repo / "pr-body.md"
        pr_body.write_text(body.replace("No findings.", "Different text."))
        self.assertEqual(self.run_hook(home, f"gh pr create --draft --body-file {pr_body}").returncode, 2)
        pr_body.write_text(body)
        self.assertEqual(self.run_hook(home, f"gh pr create --draft --body-file {pr_body}").returncode, 0)

    def test_installed_pack_leaves_other_branches_open(self) -> None:
        git(self.repo, "checkout", "-q", "-b", OTHER)
        for layout in (NEUTRAL, LEGACY):
            with self.subTest(layout=layout[0]):
                home = self.home_with_pack(layout)
                self.assertEqual(self.run_hook(home, "git push -u origin HEAD").returncode, 0)
                self.assertEqual(self.run_hook(home, "gh pr create --draft --body x").returncode, 0)


if __name__ == "__main__":
    unittest.main()

#!/usr/bin/env python3
"""Unit tests for scripts/changelog.py."""

from __future__ import annotations

import contextlib
import io
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import changelog  # noqa: E402


BASE_CHANGELOG = """\
# Changelog

All notable changes to this project will be documented in this file.

## Unreleased

Unreleased entries live as individual files in [`changelog.d/`](changelog.d/) so parallel pull requests do not conflict. They are folded into this file when cutting a release.

## [0.40.0] - 2026-12-07

### Added

- Existing released entry.
"""


class ChangelogTestCase(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        (self.root / "CHANGELOG.md").write_text(BASE_CHANGELOG, encoding="utf-8")
        (self.root / "changelog.d").mkdir()
        (self.root / "changelog.d" / "README.md").write_text("# Fragments\n", encoding="utf-8")

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def write_fragment(self, name: str, content: str) -> Path:
        path = self.root / "changelog.d" / name
        path.write_text(content, encoding="utf-8")
        return path

    def run_cli(self, *args: str) -> tuple[int, str, str]:
        stdout = io.StringIO()
        stderr = io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            code = changelog.main(["--root", str(self.root), *args])
        return code, stdout.getvalue(), stderr.getvalue()

    def test_check_passes_with_no_fragments(self) -> None:
        code, out, err = self.run_cli("check")
        self.assertEqual(code, 0, err)
        self.assertIn("0 changelog fragments", out)

    def test_check_ignores_ds_store_and_readme(self) -> None:
        (self.root / "changelog.d" / ".DS_Store").write_bytes(b"\x00\x01")
        code, out, err = self.run_cli("check")
        self.assertEqual(code, 0, err)
        self.assertIn("0 changelog fragments", out)

    def test_check_valid_multi_section_and_multiline_fragment(self) -> None:
        self.write_fragment(
            "tem-100-agent-cap.md",
            (
                "### Fixed\n\n"
                "- **Fix agent cap counting.** Idle tabs no longer hold slots.\n"
                "  Wrapped continuation line stays intact.\n\n"
                "  Second paragraph under the same bullet.\n\n"
                "### Changed\n\n"
                "- Updated cap behavior:\n"
                "  - Working agents count.\n"
                "  - Waiting agents count.\n"
                "  ```sh\n"
                "  ### comment inside code block is not a heading\n"
                "  tempest agent list\n"
                "  ```\n"
            ),
        )
        code, out, err = self.run_cli("check")
        self.assertEqual(code, 0, err)
        self.assertIn("1 changelog fragment", out)

    def test_rejects_unreleased_entries_in_changelog_md(self) -> None:
        (self.root / "CHANGELOG.md").write_text(
            "# Changelog\n\n## Unreleased\n\n### Added\n\n- Sneaky direct entry.\n\n## [0.40.0] - 2026-12-07\n",
            encoding="utf-8",
        )
        code, _, err = self.run_cli("check")
        self.assertEqual(code, 1)
        self.assertIn("unexpected heading '### Added'", err)
        self.assertIn("unexpected bullet under '## Unreleased'", err)

    def test_rejects_missing_unreleased_heading(self) -> None:
        (self.root / "CHANGELOG.md").write_text(
            "# Changelog\n\n## [0.40.0] - 2026-12-07\n\n### Added\n\n- Entry.\n",
            encoding="utf-8",
        )
        code, _, err = self.run_cli("check")
        self.assertEqual(code, 1)
        self.assertIn("missing '## Unreleased' heading", err)

    def test_rejects_invalid_fragment_files_and_structures(self) -> None:
        # Subdirectory
        (self.root / "changelog.d" / "added").mkdir()
        code, _, err = self.run_cli("check")
        self.assertEqual(code, 1)
        self.assertIn("subdirectories are not allowed", err)
        (self.root / "changelog.d" / "added").rmdir()

        # Non-md file
        self.write_fragment("notes.txt", "### Added\n\n- Something.\n")
        code, _, err = self.run_cli("check")
        self.assertEqual(code, 1)
        self.assertIn("invalid fragment filename", err)
        (self.root / "changelog.d" / "notes.txt").unlink()

        # Symlink
        target = self.root / "outside.md"
        target.write_text("### Added\n\n- Outside.\n", encoding="utf-8")
        (self.root / "changelog.d" / "link.md").symlink_to(target)
        code, _, err = self.run_cli("check")
        self.assertEqual(code, 1)
        self.assertIn("symlinks are not allowed", err)
        (self.root / "changelog.d" / "link.md").unlink()

    def test_rejects_malformed_fragment_contents(self) -> None:
        cases = [
            ("empty.md", "   \n\n", "fragment file is empty"),
            ("no-heading.md", "- Bullet without heading.\n", "content must appear under a heading"),
            ("bad-heading.md", "### Security\n\n- Something.\n", "invalid heading '### Security'"),
            ("dup-heading.md", "### Added\n\n- One.\n\n### Added\n\n- Two.\n", "duplicate heading '### Added'"),
            ("empty-section.md", "### Added\n\n- One.\n\n### Fixed\n", "heading '### Fixed' has no entries"),
            ("star-bullet.md", "### Fixed\n\n* Wrong bullet.\n", "use '- ' (hyphen)"),
            ("empty-bullet.md", "### Fixed\n\n-   \n", "empty bullet item"),
            ("plain-text.md", "### Changed\n\nForgot the bullet.\n", "must start with '- '"),
            ("bad-indent.md", "### Changed\n\n- First line.\nsecond line.\n", "must be indented"),
            ("unclosed-fence.md", "### Added\n\n- Code:\n  ```\n  hello\n", "unclosed fenced code block"),
        ]
        for filename, content, expected_err in cases:
            with self.subTest(filename=filename):
                frag = self.write_fragment(filename, content)
                try:
                    code, _, err = self.run_cli("check")
                    self.assertEqual(code, 1)
                    self.assertIn(expected_err, err)
                finally:
                    frag.unlink()

    def test_list_and_preview_ordering_and_empty_behavior(self) -> None:
        code, out, _ = self.run_cli("preview")
        self.assertEqual(code, 0)
        self.assertEqual(out, "")

        code, _, err = self.run_cli("preview", "--require-entries")
        self.assertEqual(code, 1)
        self.assertIn("No unreleased changelog fragments", err)

        self.write_fragment("b-fix.md", "### Fixed\n\n- Fix B.\n")
        self.write_fragment("a-add.md", "### Added\n\n- Add A.\n")
        self.write_fragment("c-both.md", "### Changed\n\n- Change C.\n\n### Added\n\n- Add C.\n")

        code, listed, err = self.run_cli("list")
        self.assertEqual(code, 0, err)
        self.assertEqual(
            listed.splitlines(),
            ["changelog.d/a-add.md", "changelog.d/b-fix.md", "changelog.d/c-both.md"],
        )

        code, preview, err = self.run_cli("preview", "--require-entries")
        self.assertEqual(code, 0, err)
        expected = (
            "### Added\n\n"
            "- Add A.\n"
            "- Add C.\n\n"
            "### Fixed\n\n"
            "- Fix B.\n\n"
            "### Changed\n\n"
            "- Change C.\n"
        )
        self.assertEqual(preview, expected)

    def test_release_dry_run_does_not_modify_files(self) -> None:
        frag = self.write_fragment("tem-10-feature.md", "### Added\n\n- **Feature.** Details.\n")
        code, out, err = self.run_cli("release", "0.41.0", "--date", "2026-12-08", "--dry-run")
        self.assertEqual(code, 0, err)
        self.assertIn("## [0.41.0] - 2026-12-08", out)
        self.assertIn("- **Feature.** Details.", out)
        self.assertIn("changelog.d/tem-10-feature.md", err)
        self.assertTrue(frag.exists())
        self.assertEqual((self.root / "CHANGELOG.md").read_text(encoding="utf-8"), BASE_CHANGELOG)

    def test_release_folds_fragments_removes_files_and_preserves_readme_and_mode(self) -> None:
        os.chmod(self.root / "CHANGELOG.md", 0o644)
        self.write_fragment("tem-10-alpha.md", "### Added\n\n- **Alpha.** First.\n")
        self.write_fragment(
            "tem-11-beta.md",
            "### Removed\n\n- Old thing.\n\n### Added\n\n- **Beta.** Second.\n",
        )

        code, out, err = self.run_cli("release", "0.41.0", "--date", "2026-12-08")
        self.assertEqual(code, 0, err)
        self.assertIn("[0.41.0] - 2026-12-08", out)

        # Fragments deleted, README preserved.
        self.assertFalse((self.root / "changelog.d" / "tem-10-alpha.md").exists())
        self.assertFalse((self.root / "changelog.d" / "tem-11-beta.md").exists())
        self.assertTrue((self.root / "changelog.d" / "README.md").exists())

        # File permissions preserved.
        mode = stat.S_IMODE((self.root / "CHANGELOG.md").stat().st_mode)
        self.assertEqual(mode, 0o644)

        updated = (self.root / "CHANGELOG.md").read_text(encoding="utf-8")
        expected = """\
# Changelog

All notable changes to this project will be documented in this file.

## Unreleased

Unreleased entries live as individual files in [`changelog.d/`](changelog.d/) so parallel pull requests do not conflict. They are folded into this file when cutting a release.

## [0.41.0] - 2026-12-08

### Added

- **Alpha.** First.
- **Beta.** Second.

### Removed

- Old thing.

## [0.40.0] - 2026-12-07

### Added

- Existing released entry.
"""
        self.assertEqual(updated, expected)

        # Check passes immediately after release.
        code, _, err = self.run_cli("check")
        self.assertEqual(code, 0, err)

        # Verify compatibility with the exact awk extraction used by .github/workflows/release.yml.
        awk_res = subprocess.run(
            [
                "awk",
                "-v",
                "version=0.41.0",
                'index($0, "## [" version "]") == 1 { found = 1; next } /^## \\[/ { if (found) exit } found',
                str(self.root / "CHANGELOG.md"),
            ],
            check=True,
            capture_output=True,
            text=True,
        )
        self.assertEqual(
            awk_res.stdout.strip(),
            "### Added\n\n- **Alpha.** First.\n- **Beta.** Second.\n\n### Removed\n\n- Old thing.",
        )

    def test_release_validation_errors(self) -> None:
        # Empty changelog.d
        code, _, err = self.run_cli("release", "0.41.0", "--date", "2026-12-08")
        self.assertEqual(code, 1)
        self.assertIn("nothing to release", err)

        self.write_fragment("tem-10.md", "### Added\n\n- Entry.\n")

        # Leading 'v' rejected
        code, _, err = self.run_cli("release", "v0.41.0", "--date", "2026-12-08")
        self.assertEqual(code, 1)
        self.assertIn("must not start with 'v'", err)

        # Invalid version
        code, _, err = self.run_cli("release", "not-a-version", "--date", "2026-12-08")
        self.assertEqual(code, 1)
        self.assertIn("invalid version", err)

        # Invalid date
        code, _, err = self.run_cli("release", "0.41.0", "--date", "2026-02-30")
        self.assertEqual(code, 1)
        self.assertIn("invalid calendar date", err)

        # Duplicate version already in CHANGELOG.md
        code, _, err = self.run_cli("release", "0.40.0", "--date", "2026-12-08")
        self.assertEqual(code, 1)
        self.assertIn("already exists", err)

        # Fragment must still exist after failed releases.
        self.assertTrue((self.root / "changelog.d" / "tem-10.md").exists())

    def test_parallel_branches_and_intervening_release_merge_without_conflict(self) -> None:
        def git(*args: str) -> None:
            subprocess.run(
                ["git", *args],
                cwd=self.root,
                check=True,
                capture_output=True,
                text=True,
                env={
                    **os.environ,
                    "GIT_AUTHOR_NAME": "Test",
                    "GIT_AUTHOR_EMAIL": "test@example.com",
                    "GIT_COMMITTER_NAME": "Test",
                    "GIT_COMMITTER_EMAIL": "test@example.com",
                },
            )

        git("init", "-b", "main")
        git("add", "CHANGELOG.md", "changelog.d/README.md")
        git("commit", "-m", "Initial")

        # Two parallel PR branches fork from the same base commit.
        git("checkout", "-b", "pr-1")
        self.write_fragment("tem-101-first.md", "### Added\n\n- First parallel feature.\n")
        git("add", "changelog.d/tem-101-first.md")
        git("commit", "-m", "PR 1")

        git("checkout", "main")
        git("checkout", "-b", "pr-2")
        self.write_fragment("tem-102-second.md", "### Added\n\n- Second parallel feature.\n")
        git("add", "changelog.d/tem-102-second.md")
        git("commit", "-m", "PR 2")

        # PR 1 merges and a release is cut on main before PR 2 merges.
        git("checkout", "main")
        git("merge", "--no-ff", "pr-1", "-m", "Merge PR 1")

        code, _, err = self.run_cli("release", "0.41.0", "--date", "2026-12-08")
        self.assertEqual(code, 0, err)
        git("add", "CHANGELOG.md", "changelog.d")
        git("commit", "-m", "Release 0.41.0")

        # PR 2 merges cleanly onto main with zero conflicts even after the release!
        git("merge", "--no-ff", "pr-2", "-m", "Merge PR 2")

        code, listed, err = self.run_cli("list")
        self.assertEqual(code, 0, err)
        self.assertEqual(listed.splitlines(), ["changelog.d/tem-102-second.md"])

        code, _, err = self.run_cli("check")
        self.assertEqual(code, 0, err)


if __name__ == "__main__":
    unittest.main()

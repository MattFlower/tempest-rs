#!/usr/bin/env python3
"""Unit tests for scripts/changelog.py."""

from __future__ import annotations

import contextlib
import io
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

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

    def test_rejects_symlinked_fragments_directory(self) -> None:
        # F1: changelog.d as a symlink must not be traversed or unlinked through.
        outside_dir = Path(tempfile.mkdtemp())
        try:
            outside_file = outside_dir / "fix.md"
            outside_file.write_text("### Fixed\n\n- Restore scrolling.\n", encoding="utf-8")
            shutil.rmtree(self.root / "changelog.d")
            (self.root / "changelog.d").symlink_to(outside_dir)

            code, _, err = self.run_cli("release", "0.41.0", "--date", "2026-12-08")
            self.assertEqual(code, 1)
            self.assertIn("symlinks are not allowed", err)
            self.assertTrue(outside_file.exists())
        finally:
            shutil.rmtree(outside_dir)

    def test_rejects_readme_case_variants_and_collisions(self) -> None:
        # F2: case variants of README.md must never be silently ignored or bypass collision checks.
        (self.root / "changelog.d" / "README.md").unlink()
        self.write_fragment("readme.md", "### Fixed\n\n- Hidden fix.\n")
        code, _, err = self.run_cli("check")
        self.assertEqual(code, 1)
        self.assertIn("reserved filename", err)
        (self.root / "changelog.d" / "readme.md").unlink()

        # Simulate a case-sensitive filesystem containing both README.md and readme.md.
        readme_upper = self.root / "changelog.d" / "README.md"
        readme_upper.write_text("# Docs\n", encoding="utf-8")
        fake_lower = self.root / "changelog.d" / "readme.md"
        with mock.patch.object(Path, "iterdir", return_value=[readme_upper, fake_lower]):
            fragments, errors = changelog.find_fragments(self.root / "changelog.d")
        self.assertEqual(fragments, [])
        self.assertTrue(any("collides case-insensitively" in e for e in errors), errors)

    def test_rejects_filename_with_trailing_newline(self) -> None:
        # F3: $ must not allow a trailing newline in fragment filenames.
        self.write_fragment("fix.md\n", "### Fixed\n\n- Restore scrolling.\n")
        code, _, err = self.run_cli("check")
        self.assertEqual(code, 1)
        self.assertIn("invalid fragment filename", err)
        self.assertIn("\\x0a", err)

    def test_rejects_unindented_line_inside_fenced_code_block(self) -> None:
        # F4: column-zero lines inside a fence could truncate release.yml's awk extraction.
        self.write_fragment(
            "fence-col0.md",
            "### Added\n\n- Example output:\n  ```text\n## [sample]\n  ```\n",
        )
        code, _, err = self.run_cli("check")
        self.assertEqual(code, 1)
        self.assertIn("indented by at least two spaces", err)

    def test_preserves_markdown_hard_line_breaks(self) -> None:
        # F5: trailing two-space Markdown hard breaks must survive preview and release.
        self.write_fragment("hard-break.md", "### Changed\n\n- Before:  \n  After.\n")
        code, preview, err = self.run_cli("preview", "--require-entries")
        self.assertEqual(code, 0, err)
        self.assertIn("- Before:  \n  After.", preview)

        code, _, err = self.run_cli("release", "0.41.0", "--date", "2026-12-08")
        self.assertEqual(code, 0, err)
        updated = (self.root / "CHANGELOG.md").read_text(encoding="utf-8")
        self.assertIn("- Before:  \n  After.", updated)

    def test_rejects_indented_bullet_under_unreleased(self) -> None:
        # F6: indented bullets under ## Unreleased must also be rejected.
        (self.root / "CHANGELOG.md").write_text(
            "# Changelog\n\n## Unreleased\n\n  - Indented bullet.\n\n## [0.40.0] - 2026-12-07\n",
            encoding="utf-8",
        )
        code, _, err = self.run_cli("check")
        self.assertEqual(code, 1)
        self.assertIn("unexpected bullet under '## Unreleased'", err)

    def test_indented_release_heading_in_code_example_does_not_block_release(self) -> None:
        # F7: an indented `## [0.41.0]` inside an earlier release's code example must not block 0.41.0.
        (self.root / "CHANGELOG.md").write_text(
            BASE_CHANGELOG
            + "- Example heading:\n  ```markdown\n  ## [0.41.0] - YYYY-MM-DD\n  ```\n",
            encoding="utf-8",
        )
        self.write_fragment("next.md", "### Added\n\n- Real 0.41.0 feature.\n")
        code, _, err = self.run_cli("release", "0.41.0", "--date", "2026-12-08")
        self.assertEqual(code, 0, err)
        updated = (self.root / "CHANGELOG.md").read_text(encoding="utf-8")
        self.assertIn("## [0.41.0] - 2026-12-08\n\n### Added\n\n- Real 0.41.0 feature.", updated)

    def test_rejects_and_sanitizes_terminal_control_sequences(self) -> None:
        # F8: ANSI escape sequences in fragments or diagnostics must never reach stdout/stderr raw.
        self.write_fragment("ansi.md", "### Fixed\n\n- Status: \x1b[31mred\n")
        code, out, err = self.run_cli("preview")
        self.assertEqual(code, 1)
        self.assertEqual(out, "")
        self.assertIn("disallowed control character", err)
        self.assertNotIn("\x1b", err)
        (self.root / "changelog.d" / "ansi.md").unlink()

        self.write_fragment("ansi-heading.md", "### Bad\x1b[31m\n\n- Entry.\n")
        code, _, err = self.run_cli("check")
        self.assertEqual(code, 1)
        self.assertNotIn("\x1b", err)

    def test_rejects_cargo_incompatible_and_multiline_versions(self) -> None:
        # F9: 4-part versions, leading zeros, and trailing newlines must be rejected before deleting fragments.
        frag = self.write_fragment("tem-99.md", "### Added\n\n- Feature.\n")
        for bad_version in ("0.41.0.1", "0.41.0\n", "01.0.0", "0.41.0-01", "0.41.0+build", "0.41.0-"):
            with self.subTest(version=bad_version):
                code, _, err = self.run_cli("release", bad_version, "--date", "2026-12-08")
                self.assertEqual(code, 1)
                self.assertIn("invalid version", err)
                self.assertNotIn("\n\n", err)
                self.assertTrue(frag.exists())

        # Valid Cargo-compatible prerelease version is accepted in dry-run.
        code, out, err = self.run_cli("release", "0.41.0-rc.1", "--date", "2026-12-08", "--dry-run")
        self.assertEqual(code, 0, err)
        self.assertIn("## [0.41.0-rc.1] - 2026-12-08", out)

        # Trailing newline in --date is also rejected.
        code, _, err = self.run_cli("release", "0.41.0", "--date", "2026-12-08\n")
        self.assertEqual(code, 1)
        self.assertIn("invalid date", err)

    def test_rejects_relative_markdown_links_in_fragments(self) -> None:
        # Review 2 F1: ../ and ./ links from changelog.d/ break when folded into root CHANGELOG.md.
        self.write_fragment("rel-link.md", "### Added\n\n- See [the README](../README.md).\n")
        code, _, err = self.run_cli("check")
        self.assertEqual(code, 1)
        self.assertIn("relative link '../README.md'", err)
        (self.root / "changelog.d" / "rel-link.md").unlink()

        # Root-relative links, URLs, and inline code examples remain valid.
        self.write_fragment(
            "ok-links.md",
            "### Added\n\n- See [README](README.md), [site](https://gotempest.net), and `[ex](../x)`.\n",
        )
        code, _, err = self.run_cli("check")
        self.assertEqual(code, 0, err)

    def test_rejects_u64_overflow_version(self) -> None:
        # Review 2 F3: Cargo requires major/minor/patch to fit in u64.
        frag = self.write_fragment("overflow.md", "### Added\n\n- Entry.\n")
        code, _, err = self.run_cli("release", "18446744073709551616.0.0", "--date", "2026-12-08")
        self.assertEqual(code, 1)
        self.assertIn("must fit in u64", err)
        self.assertTrue(frag.exists())

    def test_allows_indented_code_block_with_fence_marker_inside_bullet(self) -> None:
        # Review 2 F4: 6-space indented `~~~` inside a bullet is an indented code block, not a fence.
        self.write_fragment(
            "indented-code.md",
            "### Added\n\n- Example marker:\n\n      ~~~\n",
        )
        code, _, err = self.run_cli("check")
        self.assertEqual(code, 0, err)

    def test_indented_fence_in_changelog_does_not_block_release_or_misplace_insertion(self) -> None:
        # Review 2 F5 & F8: 0-3 space indented fences in CHANGELOG.md are tracked for both
        # duplicate-version detection and release insertion.
        (self.root / "CHANGELOG.md").write_text(
            "# Changelog\n\n"
            "## Unreleased\n\n"
            "~~~markdown\n"
            "## Example\n"
            "~~~\n\n"
            "## [0.40.0] - 2026-12-07\n\n"
            "### Added\n\n"
            "- Historical example:\n"
            "  ~~~markdown\n"
            "## [0.41.0]\n"
            "  ~~~\n",
            encoding="utf-8",
        )
        self.write_fragment("real.md", "### Added\n\n- Real 0.41.0 change.\n")
        code, _, err = self.run_cli("release", "0.41.0", "--date", "2026-12-08")
        self.assertEqual(code, 0, err)
        updated = (self.root / "CHANGELOG.md").read_text(encoding="utf-8")
        # Inserted AFTER the closing ~~~ of Unreleased, right before ## [0.40.0].
        self.assertIn("~~~\n\n## [0.41.0] - 2026-12-08\n\n### Added\n\n- Real 0.41.0 change.\n\n## [0.40.0]", updated)

    def test_rejects_fifo_named_pipe_without_blocking(self) -> None:
        # Review 2 F6: FIFOs in changelog.d/ must be rejected without opening/blocking.
        fifo = self.root / "changelog.d" / "pending.md"
        os.mkfifo(fifo)
        code, _, err = self.run_cli("check")
        self.assertEqual(code, 1)
        self.assertIn("only regular files are allowed", err)

    def test_rejects_tab_separated_bullet_under_unreleased(self) -> None:
        # Review 2 F7: `-\t` list items under ## Unreleased must be rejected.
        (self.root / "CHANGELOG.md").write_text(
            "# Changelog\n\n## Unreleased\n\n-\tFixed terminal resizing.\n\n## [0.40.0] - 2026-12-07\n",
            encoding="utf-8",
        )
        code, _, err = self.run_cli("check")
        self.assertEqual(code, 1)
        self.assertIn("unexpected bullet under '## Unreleased'", err)

    def test_sanitizes_control_sequences_in_unknown_cli_options(self) -> None:
        # Review 2 F9: argparse errors must escape terminal control sequences.
        stdout = io.StringIO()
        stderr = io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            with self.assertRaises(SystemExit) as cm:
                changelog.main(["check", "--unknown=\x1b[31mexample"])
        self.assertEqual(cm.exception.code, 2)
        self.assertIn("\\x1b[31mexample", stderr.getvalue())
        self.assertNotIn("\x1b", stderr.getvalue())


if __name__ == "__main__":
    unittest.main()

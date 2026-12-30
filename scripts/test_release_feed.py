#!/usr/bin/env python3
"""Unit tests for scripts/release_feed.py."""

from __future__ import annotations

import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import release_feed  # noqa: E402


class ReleaseFeedTest(unittest.TestCase):
    def setUp(self) -> None:
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.dir = Path(scratch.name)
        self.notes = self.dir / "release_notes.md"
        self.notes.write_text('\n### Fixed\n\n- "Quotes", a \\ and an é.\n\n', encoding="utf-8")
        self.zip = self.dir / "Tempest.zip"
        self.zip.write_bytes(b"abc")

    def run_main(self, *assets: Path) -> tuple[int, str, str]:
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = release_feed.main(
                ["v1.2.3", "--repository", "o/r", "--notes", str(self.notes), *map(str, assets)]
            )
        return code, out.getvalue(), err.getvalue()

    def test_the_release_is_described_as_githubs_api_does(self) -> None:
        code, out, _ = self.run_main(self.zip)
        self.assertEqual(code, 0)
        self.assertEqual(
            json.loads(out),
            {
                "tag_name": "v1.2.3",
                "draft": False,
                "prerelease": False,
                "html_url": "https://github.com/o/r/releases/tag/v1.2.3",
                "body": '### Fixed\n\n- "Quotes", a \\ and an é.',
                "assets": [
                    {
                        "name": "Tempest.zip",
                        "size": 3,
                        "digest": "sha256:"
                        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
                        "browser_download_url": "https://github.com/o/r/releases/download/v1.2.3/Tempest.zip",
                    }
                ],
            },
        )

    def test_a_missing_asset_fails_and_describes_nothing(self) -> None:
        code, out, err = self.run_main(self.zip, self.dir / "SHA256SUMS")
        self.assertEqual(code, 1)
        self.assertEqual(out, "")
        self.assertIn("SHA256SUMS", err)


if __name__ == "__main__":
    unittest.main()

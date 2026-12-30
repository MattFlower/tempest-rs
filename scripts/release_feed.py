#!/usr/bin/env python3
"""Describe a release in the file Tempest's update check reads.

    scripts/release_feed.py v1.2.3 --repository OWNER/NAME --notes FILE ASSET... > latest.json

The release workflow attaches the result to the release as `latest.json`, so
that `https://github.com/OWNER/NAME/releases/latest/download/latest.json` is
always the latest release's. The update check reads it there rather than from
GitHub's API, which allows 60 anonymous requests an hour for everything behind
one address and refuses the check once something else has used them up.

It has the fields of GitHub's own description of a release that the updater
reads (`parse_release` in crates/tempest-core/src/update.rs), under the same
names, so TEMPEST_UPDATE_FEED can point at either.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import sys
from pathlib import Path
from typing import Any, Dict, List, Sequence


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as file:
        for chunk in iter(lambda: file.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def describe(tag: str, repository: str, notes: str, assets: Sequence[Path]) -> Dict[str, Any]:
    releases = f"https://github.com/{repository}/releases"
    described: List[Dict[str, Any]] = [
        {
            "name": asset.name,
            "size": asset.stat().st_size,
            "digest": f"sha256:{sha256(asset)}",
            # The tag's own address, not "latest": a release published
            # between the check and the download must not be mixed in.
            "browser_download_url": f"{releases}/download/{tag}/{asset.name}",
        }
        for asset in assets
    ]
    return {
        "tag_name": tag,
        "draft": False,
        "prerelease": False,
        "html_url": f"{releases}/tag/{tag}",
        "body": notes,
        "assets": described,
    }


def main(argv: Sequence[str]) -> int:
    parser = argparse.ArgumentParser(description="Describe a release for Tempest's update check.")
    parser.add_argument("tag")
    parser.add_argument("--repository", required=True, metavar="OWNER/NAME")
    parser.add_argument("--notes", required=True, type=Path, metavar="FILE")
    parser.add_argument("assets", nargs="+", type=Path, metavar="ASSET")
    args = parser.parse_args(argv)
    try:
        notes = args.notes.read_text(encoding="utf-8").strip()
        release = describe(args.tag, args.repository, notes, args.assets)
    except OSError as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return 1
    print(json.dumps(release, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

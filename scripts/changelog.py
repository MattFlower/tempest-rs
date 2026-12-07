#!/usr/bin/env python3
"""Manage unreleased changelog fragments in changelog.d/ and fold them into CHANGELOG.md.

Each pull request adds a standalone Markdown fragment under `changelog.d/` so
parallel pull requests never conflict on `CHANGELOG.md`. At release time,
`scripts/changelog.py release <VERSION>` validates all fragments, prepends the
formatted `## [<VERSION>] - <YYYY-MM-DD>` section to `CHANGELOG.md`, and removes
the consumed fragment files.
"""

from __future__ import annotations

import argparse
import datetime
import os
import re
import sys
import tempfile
from pathlib import Path
from typing import Dict, List, Sequence, Tuple

SECTIONS: Tuple[str, ...] = ("Added", "Fixed", "Changed", "Removed")
SECTION_HEADERS: Dict[str, str] = {f"### {name}": name for name in SECTIONS}

UNRELEASED_HEADING = "## Unreleased"
# Strict SemVer 2.0.0 (MAJOR.MINOR.PATCH with optional -prerelease) compatible
# with both Cargo.toml (u64 components) and .github/workflows/release.yml.
_NUM_ID = r"(?:0|[1-9][0-9]*)"
_PRE_ID = r"(?:0|[1-9][0-9]*|[0-9]*[A-Za-z][0-9A-Za-z]*)"
VERSION_RE = re.compile(rf"^{_NUM_ID}\.{_NUM_ID}\.{_NUM_ID}(?:-{_PRE_ID}(?:\.{_PRE_ID})*)?\Z")
U64_MAX = (1 << 64) - 1
DATE_RE = re.compile(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}\Z")
RELEASE_HEADING_RE = re.compile(r"^## \[([^\]]+)\](?:\s*-\s*.*)?\Z")
FRAGMENT_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*\.md\Z")
# Inside a "- " list item (content offset 2), CommonMark allows 0-3 extra spaces
# before a fenced code block; 6+ spaces starts an indented code block instead.
FENCE_RE = re.compile(r"^ {2,5}(`{3,}|~{3,})")
TOP_LEVEL_FENCE_RE = re.compile(r"^ {0,3}(`{3,}|~{3,})")
UNRELEASED_BULLET_RE = re.compile(r"^[-*+][ \t]")
INLINE_CODE_RE = re.compile(r"(`+)(?:(?!\1).)*?\1")
RELATIVE_MD_LINK_RE = re.compile(r"\]\(\s*<?(\.{1,2}/[^)\s>]+)")
RELATIVE_REF_LINK_RE = re.compile(r"^\s*\[[^\]]+\]:\s*<?(\.{1,2}/[^\s>]+)")
CONTROL_CHAR_RE = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f]")

IGNORED_EXACT_NAMES = {"README.md", ".DS_Store"}
RESERVED_LOWER_NAMES = {name.lower() for name in IGNORED_EXACT_NAMES}


def sanitize_terminal_text(text: str) -> str:
    """Escape ASCII and C1 control characters before emitting text to a terminal."""
    return re.sub(
        r"[\x00-\x1f\x7f-\x9f]",
        lambda match: f"\\x{ord(match.group(0)):02x}",
        text,
    )


def _is_opening_fence(line: str, pattern: re.Pattern[str]) -> Tuple[str, int] | None:
    match = pattern.match(line)
    if not match:
        return None
    marker = match.group(1)
    # In CommonMark, backtick fence info strings cannot contain backticks.
    if marker[0] == "`" and "`" in line[match.end():]:
        return None
    return (marker[0], len(marker))


def _is_closing_fence(line: str, pattern: re.Pattern[str], active: Tuple[str, int]) -> bool:
    match = pattern.match(line)
    if not match:
        return False
    marker = match.group(1)
    return (
        marker[0] == active[0]
        and len(marker) >= active[1]
        and line[match.end():].strip() == ""
    )


def _iter_lines_with_fence_state(lines: Sequence[str]) -> List[Tuple[int, str, bool]]:
    """Annotate each line with whether it lies inside a CommonMark fenced code block."""
    annotated: List[Tuple[int, str, bool]] = []
    active_fence: Tuple[str, int] | None = None
    for idx, line in enumerate(lines):
        if active_fence is not None:
            annotated.append((idx, line, True))
            if _is_closing_fence(line, TOP_LEVEL_FENCE_RE, active_fence):
                active_fence = None
            continue
        opened = _is_opening_fence(line, TOP_LEVEL_FENCE_RE)
        if opened is not None:
            active_fence = opened
            annotated.append((idx, line, True))
            continue
        annotated.append((idx, line, False))
    return annotated


def _find_relative_links(line: str) -> List[str]:
    """Return any ./ or ../ Markdown link destinations on `line` outside inline code."""
    without_code = INLINE_CODE_RE.sub("", line)
    matches = RELATIVE_MD_LINK_RE.findall(without_code)
    ref_match = RELATIVE_REF_LINK_RE.match(without_code)
    if ref_match:
        matches.append(ref_match.group(1))
    return matches


class ChangelogError(Exception):
    """Validation or operational error with one or more diagnostic messages."""

    def __init__(self, errors: Sequence[str]) -> None:
        self.errors = list(errors)
        super().__init__("\n".join(self.errors))


def default_repo_root() -> Path:
    return Path(__file__).resolve().parent.parent


def find_fragments(fragments_dir: Path) -> Tuple[List[Path], List[str]]:
    """Return sorted fragment paths and any directory-level validation errors."""
    errors: List[str] = []
    if fragments_dir.is_symlink():
        errors.append(f"{fragments_dir}: symlinks are not allowed for changelog.d/")
        return [], errors
    if not fragments_dir.exists():
        errors.append(f"{fragments_dir}: directory does not exist")
        return [], errors
    if not fragments_dir.is_dir():
        errors.append(f"{fragments_dir}: expected a directory")
        return [], errors

    fragments: List[Path] = []
    seen_lower: Dict[str, str] = {}
    for entry in sorted(fragments_dir.iterdir(), key=lambda p: (p.name.lower(), p.name)):
        lower = entry.name.lower()
        safe_name = sanitize_terminal_text(entry.name)
        if lower in seen_lower:
            errors.append(
                f"changelog.d/{safe_name}: filename collides case-insensitively with "
                f"changelog.d/{sanitize_terminal_text(seen_lower[lower])}"
            )
            continue
        seen_lower[lower] = entry.name

        if entry.name in IGNORED_EXACT_NAMES and entry.is_file() and not entry.is_symlink():
            continue
        if entry.is_symlink():
            errors.append(f"changelog.d/{safe_name}: symlinks are not allowed in changelog.d/")
            continue
        if entry.is_dir():
            errors.append(
                f"changelog.d/{safe_name}/: subdirectories are not allowed; "
                "place .md fragment files directly in changelog.d/"
            )
            continue
        if not entry.is_file():
            errors.append(
                f"changelog.d/{safe_name}: only regular files are allowed in changelog.d/"
            )
            continue
        if lower in RESERVED_LOWER_NAMES:
            errors.append(
                f"changelog.d/{safe_name}: reserved filename; do not add case variants of README.md or .DS_Store"
            )
            continue
        if not FRAGMENT_NAME_RE.match(entry.name) or ".." in entry.name:
            errors.append(
                f"changelog.d/{safe_name}: invalid fragment filename; "
                "use an ASCII slug ending in .md (for example tem-42-fix-resize.md)"
            )
            continue
        fragments.append(entry)

    return fragments, errors


def parse_fragment(path: Path, display_path: str) -> Tuple[Dict[str, List[str]], List[str]]:
    """Parse and validate a single changelog fragment file.

    Returns (sections_map, errors) where sections_map maps section name
    ("Added", "Fixed", "Changed", "Removed") to a list of formatted bullet strings.
    """
    errors: List[str] = []
    try:
        raw = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as exc:
        return {}, [f"{display_path}: failed to read UTF-8 file: {exc}"]

    lines = raw.replace("\r\n", "\n").replace("\r", "\n").split("\n")
    if not any(line.strip() for line in lines):
        return {}, [f"{display_path}: fragment file is empty"]

    sections: Dict[str, List[str]] = {}
    current_section: str | None = None
    current_bullet: List[str] | None = None
    active_fence: Tuple[str, int] | None = None  # (fence_char, fence_len)

    def flush_bullet() -> None:
        nonlocal current_bullet
        if current_bullet is not None and current_section is not None:
            while current_bullet and current_bullet[-1] == "":
                current_bullet.pop()
            sections[current_section].append("\n".join(current_bullet))
            current_bullet = None

    for lineno, line in enumerate(lines, start=1):
        if CONTROL_CHAR_RE.search(line):
            errors.append(
                f"{display_path}:{lineno}: disallowed control character in changelog fragment"
            )
            continue

        stripped = line.strip()

        # Track fenced code blocks indented inside a bullet so `### ` lines
        # inside code examples are not misinterpreted as section headings.
        if current_bullet is not None:
            if active_fence is not None:
                if stripped == "":
                    current_bullet.append("")
                    continue
                if not line.startswith("  "):
                    errors.append(
                        f"{display_path}:{lineno}: lines inside a fenced code block must be "
                        "indented by at least two spaces"
                    )
                    continue
                if _is_closing_fence(line, FENCE_RE, active_fence):
                    active_fence = None
                current_bullet.append(line)
                continue
            opened = _is_opening_fence(line, FENCE_RE)
            if opened is not None:
                active_fence = opened
                current_bullet.append(line)
                continue

        if stripped == "":
            if current_bullet is not None:
                current_bullet.append("")
            continue

        if line.startswith("#"):
            flush_bullet()
            header = line.rstrip()
            if header in SECTION_HEADERS:
                sec = SECTION_HEADERS[header]
                if sec in sections:
                    errors.append(
                        f"{display_path}:{lineno}: duplicate heading '{header}' in the same fragment"
                    )
                else:
                    sections[sec] = []
                current_section = sec
            else:
                allowed = ", ".join(SECTION_HEADERS.keys())
                errors.append(
                    f"{display_path}:{lineno}: invalid heading '{sanitize_terminal_text(header)}'; "
                    f"expected one of: {allowed}"
                )
                current_section = None
            continue

        if current_section is None:
            errors.append(
                f"{display_path}:{lineno}: content must appear under a heading "
                "(### Added, ### Fixed, ### Changed, or ### Removed)"
            )
            continue

        if line.startswith("- "):
            flush_bullet()
            if line[2:].strip() == "":
                errors.append(f"{display_path}:{lineno}: empty bullet item")
                current_bullet = None
            else:
                for rel_link in _find_relative_links(line):
                    errors.append(
                        f"{display_path}:{lineno}: relative link '{rel_link}' breaks when folded "
                        "into CHANGELOG.md; use a repository-root-relative path or a full URL"
                    )
                current_bullet = [line]
            continue

        if line.startswith(("* ", "+ ")):
            errors.append(
                f"{display_path}:{lineno}: use '- ' (hyphen) for top-level changelog bullets"
            )
            continue

        if line.startswith("  ") and current_bullet is not None:
            if not line.startswith("      "):
                for rel_link in _find_relative_links(line):
                    errors.append(
                        f"{display_path}:{lineno}: relative link '{rel_link}' breaks when folded "
                        "into CHANGELOG.md; use a repository-root-relative path or a full URL"
                    )
            current_bullet.append(line)
            continue

        if current_bullet is None:
            errors.append(
                f"{display_path}:{lineno}: entries under '### {current_section}' "
                "must start with '- '"
            )
        else:
            errors.append(
                f"{display_path}:{lineno}: continuation lines must be indented "
                "by at least two spaces (or start a new '- ' bullet)"
            )

    if active_fence is not None:
        errors.append(f"{display_path}: unclosed fenced code block inside bullet")

    flush_bullet()

    for sec, bullets in sections.items():
        if not bullets:
            errors.append(
                f"{display_path}: heading '### {sec}' has no entries; remove empty headings"
            )

    if not sections and not errors:
        errors.append(
            f"{display_path}: no changelog entries found; add a ### Added, ### Fixed, "
            "### Changed, or ### Removed heading"
        )

    return sections, errors


def validate_changelog_md(changelog_path: Path) -> Tuple[str, List[str]]:
    """Read and validate CHANGELOG.md's Unreleased section.

    Ensures `## Unreleased` exists and has no `### ` subsections or bullet
    entries (which belong in `changelog.d/` instead).
    """
    if not changelog_path.is_file():
        return "", [f"{changelog_path.name}: file does not exist"]

    try:
        content = changelog_path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as exc:
        return "", [f"{changelog_path.name}: failed to read UTF-8 file: {exc}"]

    normalized = content.replace("\r\n", "\n").replace("\r", "\n")
    lines = normalized.split("\n")
    annotated = _iter_lines_with_fence_state(lines)

    unreleased_idx: int | None = None
    for idx, line, in_fence in annotated:
        if not in_fence and line.rstrip() == UNRELEASED_HEADING:
            unreleased_idx = idx
            break

    if unreleased_idx is None:
        return normalized, [f"{changelog_path.name}: missing '{UNRELEASED_HEADING}' heading"]

    errors: List[str] = []
    for idx, line, in_fence in annotated[unreleased_idx + 1:]:
        if not in_fence and line.startswith("## "):
            break
        if in_fence:
            continue
        lineno = idx + 1
        stripped = line.lstrip()
        if stripped.startswith("#"):
            errors.append(
                f"{changelog_path.name}:{lineno}: unexpected heading "
                f"'{sanitize_terminal_text(line.strip())}' under '{UNRELEASED_HEADING}'; "
                "add unreleased entries as a new file in changelog.d/ instead"
            )
        elif UNRELEASED_BULLET_RE.match(stripped):
            errors.append(
                f"{changelog_path.name}:{lineno}: unexpected bullet under '{UNRELEASED_HEADING}'; "
                "add unreleased entries as a new file in changelog.d/ instead"
            )

    return normalized, errors


def collect_all(root: Path) -> Tuple[str, List[Path], Dict[str, List[str]]]:
    """Validate CHANGELOG.md and all fragments in changelog.d/.

    Returns (changelog_text, fragment_paths, merged_sections) or raises ChangelogError.
    """
    changelog_path = root / "CHANGELOG.md"
    fragments_dir = root / "changelog.d"

    changelog_text, errors = validate_changelog_md(changelog_path)
    fragments, dir_errors = find_fragments(fragments_dir)
    errors.extend(dir_errors)

    merged: Dict[str, List[str]] = {sec: [] for sec in SECTIONS}
    for frag in fragments:
        rel = f"changelog.d/{frag.name}"
        sec_map, frag_errors = parse_fragment(frag, rel)
        errors.extend(frag_errors)
        for sec, bullets in sec_map.items():
            merged[sec].extend(bullets)

    if errors:
        raise ChangelogError(errors)

    return changelog_text, fragments, merged


def render_sections(merged: Dict[str, List[str]]) -> str:
    """Render non-empty sections in canonical Keep a Changelog order."""
    blocks: List[str] = []
    for sec in SECTIONS:
        bullets = merged.get(sec, [])
        if not bullets:
            continue
        body = "\n".join(bullets)
        blocks.append(f"### {sec}\n\n{body}")
    return "\n\n".join(blocks)


def insert_release_section(changelog_text: str, version: str, release_date: str, rendered_sections: str) -> str:
    """Insert `## [VERSION] - YYYY-MM-DD` immediately before the first release heading."""
    lines = changelog_text.split("\n")
    annotated = _iter_lines_with_fence_state(lines)

    for idx, line, in_fence in annotated:
        if in_fence:
            continue
        match = RELEASE_HEADING_RE.match(line.rstrip())
        if match and match.group(1) == version:
            raise ChangelogError([f"CHANGELOG.md:{idx + 1}: release '## [{version}]' already exists"])

    unreleased_idx: int | None = None
    for idx, line, in_fence in annotated:
        if not in_fence and line.rstrip() == UNRELEASED_HEADING:
            unreleased_idx = idx
            break
    if unreleased_idx is None:
        raise ChangelogError([f"CHANGELOG.md: missing '{UNRELEASED_HEADING}' heading"])

    insert_idx: int | None = None
    for idx, line, in_fence in annotated[unreleased_idx + 1:]:
        if not in_fence and line.startswith("## "):
            insert_idx = idx
            break

    release_block = f"## [{version}] - {release_date}\n\n{rendered_sections}"

    if insert_idx is None:
        before = "\n".join(lines).rstrip("\n")
        return f"{before}\n\n{release_block}\n"

    before = "\n".join(lines[:insert_idx]).rstrip("\n")
    after = "\n".join(lines[insert_idx:]).lstrip("\n")
    result = f"{before}\n\n{release_block}\n\n{after}"
    if not result.endswith("\n"):
        result += "\n"
    return result


def atomic_write_text(path: Path, text: str) -> None:
    """Atomically write UTF-8 text with LF newlines to `path`, preserving file mode."""
    mode = (path.stat().st_mode & 0o777) if path.exists() else 0o644
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=str(path.parent))
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as handle:
            handle.write(text)
        os.chmod(tmp_path, mode)
        os.replace(tmp_path, path)
    except BaseException:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def cmd_check(root: Path) -> int:
    _, fragments, _ = collect_all(root)
    count = len(fragments)
    noun = "fragment" if count == 1 else "fragments"
    print(f"OK: CHANGELOG.md and {count} changelog {noun} in changelog.d/ are valid.")
    return 0


def cmd_list(root: Path) -> int:
    _, fragments, _ = collect_all(root)
    for frag in fragments:
        print(f"changelog.d/{frag.name}")
    return 0


def cmd_preview(root: Path, require_entries: bool) -> int:
    _, fragments, merged = collect_all(root)
    rendered = render_sections(merged)
    if not rendered:
        if require_entries:
            print("No unreleased changelog fragments found in changelog.d/.", file=sys.stderr)
            return 1
        print("No unreleased changelog fragments found in changelog.d/.", file=sys.stderr)
        return 0
    print(rendered)
    return 0


def cmd_release(root: Path, version: str, release_date: str | None, dry_run: bool) -> int:
    if version.startswith("v"):
        raise ChangelogError([f"version '{version}' must not start with 'v' (use '{version[1:]}')"])
    if not VERSION_RE.match(version):
        raise ChangelogError([f"invalid version '{version}'; expected semver such as 0.41.0"])
    core_parts = [int(part) for part in version.split("-", 1)[0].split(".")]
    if any(part > U64_MAX for part in core_parts):
        raise ChangelogError(
            [f"invalid version '{version}'; major, minor, and patch numbers must fit in u64"]
        )

    if release_date is None:
        release_date = datetime.date.today().isoformat()
    else:
        if not DATE_RE.match(release_date):
            raise ChangelogError([f"invalid date '{release_date}'; expected YYYY-MM-DD"])
        try:
            datetime.date.fromisoformat(release_date)
        except ValueError as exc:
            raise ChangelogError([f"invalid calendar date '{release_date}': {exc}"]) from exc

    changelog_text, fragments, merged = collect_all(root)
    if not fragments:
        raise ChangelogError(["no unreleased changelog fragments in changelog.d/; nothing to release"])

    rendered = render_sections(merged)
    updated = insert_release_section(changelog_text, version, release_date, rendered)

    if dry_run:
        print(f"## [{version}] - {release_date}\n\n{rendered}\n")
        print("Fragments that would be removed:", file=sys.stderr)
        for frag in fragments:
            print(f"  changelog.d/{frag.name}", file=sys.stderr)
        return 0

    atomic_write_text(root / "CHANGELOG.md", updated)
    for frag in fragments:
        frag.unlink()

    noun = "fragment" if len(fragments) == 1 else "fragments"
    print(f"Updated CHANGELOG.md for [{version}] - {release_date} from {len(fragments)} {noun}.")
    return 0


class _SafeArgumentParser(argparse.ArgumentParser):
    """ArgumentParser that escapes terminal control sequences in error diagnostics."""

    def error(self, message: str) -> None:
        self.print_usage(sys.stderr)
        safe_prog = sanitize_terminal_text(self.prog)
        safe_msg = sanitize_terminal_text(message)
        self.exit(2, f"{safe_prog}: error: {safe_msg}\n")


def build_parser() -> argparse.ArgumentParser:
    parser = _SafeArgumentParser(
        description="Validate, preview, and fold changelog.d/ fragments into CHANGELOG.md."
    )
    parser.add_argument(
        "--root",
        type=Path,
        default=None,
        help="Repository root directory (defaults to parent of scripts/).",
    )

    subparsers = parser.add_subparsers(dest="command", required=True)

    subparsers.add_parser("check", help="Validate CHANGELOG.md and all fragments in changelog.d/.")
    subparsers.add_parser("list", help="List pending fragment files in changelog.d/.")

    preview_p = subparsers.add_parser(
        "preview", help="Render unreleased fragments into Keep a Changelog Markdown."
    )
    preview_p.add_argument(
        "--require-entries",
        action="store_true",
        help="Exit non-zero if there are no unreleased fragments.",
    )

    release_p = subparsers.add_parser(
        "release",
        help="Fold all changelog.d/ fragments into CHANGELOG.md under a new version heading.",
    )
    release_p.add_argument("version", help="Release version without leading 'v', e.g. 0.41.0.")
    release_p.add_argument(
        "--date",
        default=None,
        help="Release date in YYYY-MM-DD format (defaults to today's local date).",
    )
    release_p.add_argument(
        "--dry-run",
        action="store_true",
        help="Print the generated release section without modifying CHANGELOG.md or removing fragments.",
    )

    return parser


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    root = args.root.resolve() if args.root is not None else default_repo_root()

    try:
        if args.command == "check":
            return cmd_check(root)
        if args.command == "list":
            return cmd_list(root)
        if args.command == "preview":
            return cmd_preview(root, require_entries=args.require_entries)
        if args.command == "release":
            return cmd_release(root, version=args.version, release_date=args.date, dry_run=args.dry_run)
    except ChangelogError as exc:
        for err in exc.errors:
            print(f"error: {sanitize_terminal_text(err)}", file=sys.stderr)
        return 1

    return 2


if __name__ == "__main__":
    raise SystemExit(main())

#!/usr/bin/env python3
"""Verify LQL documentation consistency and fenced LQL examples.

Checks performed:
1. ``README.md`` reports the same crate version as ``Cargo.toml``.
2. ``PLAN.md`` retains its ``Status: HISTORICAL`` banner near the top.
3. Every fenced ``lql`` code block in ``README.md`` passes
   ``cargo run --quiet --bin lql -- check``.

Exit status is 0 when all checks pass, 1 otherwise. Uses Python 3 stdlib only.
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path

try:
    import tomllib
except ModuleNotFoundError:  # pragma: no cover - Python < 3.11 fallback
    tomllib = None  # type: ignore[assignment]

REPO_ROOT = Path(__file__).resolve().parent.parent
HISTORICAL_MARKER = "Status: HISTORICAL"
README_VERSION_RE = re.compile(r"^\s*-\s*Version:\s*`(?P<version>\d+\.\d+\.\d+)`\s*$")
CARGO_VERSION_RE = re.compile(r'^\s*version\s*=\s*"(?P<version>\d+\.\d+\.\d+)"\s*$', re.MULTILINE)
FENCE_OPEN_RE = re.compile(r"^(?P<fence>`{3,}|~{3,})\s*(?P<lang>[^\s`~]*)\s*$")


def cargo_package_version(cargo_toml: Path) -> str:
    """Extract ``[package].version`` from ``Cargo.toml``."""
    text = cargo_toml.read_text(encoding="utf-8")
    if tomllib is not None:
        data = tomllib.loads(text)
        version = data.get("package", {}).get("version")
        if isinstance(version, str) and version:
            return version
        raise ValueError(f"could not find [package].version in {cargo_toml}")
    match = CARGO_VERSION_RE.search(text)
    if match is None:
        raise ValueError(f"could not find package version in {cargo_toml}")
    return match.group("version")


def check_readme_version(root: Path, expected_version: str) -> list[str]:
    """Verify ``README.md`` declares the same version as ``Cargo.toml``."""
    readme = root / "README.md"
    if not readme.is_file():
        return ["README.md: file is missing"]

    found_versions: list[tuple[int, str]] = []
    for lineno, line in enumerate(readme.read_text(encoding="utf-8").splitlines(), 1):
        match = README_VERSION_RE.match(line)
        if match is not None:
            found_versions.append((lineno, match.group("version")))

    if not found_versions:
        return [
            f"README.md: missing '- Version: `{expected_version}`' declaration"
        ]

    errors: list[str] = []
    for lineno, found in found_versions:
        if found != expected_version:
            errors.append(
                f"README.md:{lineno}: documented version `{found}` does not match "
                f"Cargo.toml version `{expected_version}`"
            )
    return errors


def check_plan_historical_banner(root: Path) -> list[str]:
    """Verify ``PLAN.md`` keeps its ``Status: HISTORICAL`` banner at the top."""
    plan = root / "PLAN.md"
    if not plan.is_file():
        return ["PLAN.md: file is missing"]

    top_lines = "\n".join(plan.read_text(encoding="utf-8").splitlines()[:20])
    if HISTORICAL_MARKER not in top_lines:
        return [
            f"PLAN.md: missing required '{HISTORICAL_MARKER}' banner in top 20 lines"
        ]
    return []


def extract_fenced_lql_blocks(markdown: str) -> list[tuple[int, str]]:
    """Return ``(start_line, content)`` tuples for all fenced ``lql`` code blocks."""
    blocks: list[tuple[int, str]] = []
    in_fence = False
    fence_char = ""
    fence_len = 0
    is_lql = False
    start_line = 0
    buf: list[str] = []

    for lineno, line in enumerate(markdown.splitlines(), 1):
        stripped = line.strip()
        if not in_fence:
            match = FENCE_OPEN_RE.match(stripped)
            if match is not None:
                fence = match.group("fence")
                in_fence = True
                fence_char = fence[0]
                fence_len = len(fence)
                is_lql = match.group("lang").lower() == "lql"
                start_line = lineno + 1
                buf = []
        else:
            if (
                len(stripped) >= fence_len
                and set(stripped) == {fence_char}
            ):
                if is_lql:
                    blocks.append((start_line, "\n".join(buf).strip()))
                in_fence = False
                is_lql = False
                buf = []
            elif is_lql:
                buf.append(line)

    return blocks


def check_readme_lql_blocks(root: Path, cargo_root: Path = REPO_ROOT) -> list[str]:
    """Validate every fenced ``lql`` block in ``README.md`` via ``lql check``."""
    readme = root / "README.md"
    if not readme.is_file():
        return ["README.md: file is missing"]

    blocks = extract_fenced_lql_blocks(readme.read_text(encoding="utf-8"))
    if not blocks:
        return ["README.md: expected at least one fenced ```lql example block"]

    errors: list[str] = []
    for lineno, query in blocks:
        if not query:
            errors.append(f"README.md:{lineno}: fenced lql block is empty")
            continue
        result = subprocess.run(
            ["cargo", "run", "--quiet", "--bin", "lql", "--", "check"],
            input=query,
            text=True,
            capture_output=True,
            cwd=cargo_root,
            check=False,
        )
        if result.returncode != 0:
            detail = (result.stderr or result.stdout).strip()
            first_line = detail.splitlines()[0] if detail else "lql check failed"
            errors.append(
                f"README.md:{lineno}: fenced lql example failed `lql check`: {first_line}"
            )
    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--root",
        type=Path,
        default=REPO_ROOT,
        help="directory containing Cargo.toml, README.md, and PLAN.md",
    )
    parser.add_argument(
        "--cargo-root",
        type=Path,
        default=REPO_ROOT,
        help="repository root used to run `cargo run --bin lql -- check`",
    )
    args = parser.parse_args(argv)

    cargo_toml = args.root / "Cargo.toml"
    if not cargo_toml.is_file():
        print(f"FAIL: {cargo_toml} not found")
        return 1
    try:
        version = cargo_package_version(cargo_toml)
    except ValueError as exc:
        print(f"FAIL: {exc}")
        return 1

    errors: list[str] = []
    errors += check_readme_version(args.root, version)
    errors += check_plan_historical_banner(args.root)
    errors += check_readme_lql_blocks(args.root, cargo_root=args.cargo_root)

    if errors:
        print("FAIL: LQL documentation verification failed")
        for error in errors:
            print(f"  - {error}")
        return 1

    print(
        f"OK: README.md matches Cargo.toml v{version}, PLAN.md is marked "
        "Status: HISTORICAL, and all fenced LQL blocks passed `lql check`"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())

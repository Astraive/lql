"""Unit tests for scripts/check_docs.py using Python stdlib unittest."""

from __future__ import annotations

import importlib.util
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location(
    "check_docs", SCRIPTS_DIR / "check_docs.py"
)
assert SPEC is not None and SPEC.loader is not None
check_docs = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = check_docs
SPEC.loader.exec_module(check_docs)


def _write_valid_fixture(root: Path, version: str = "0.5.1") -> None:
    (root / "Cargo.toml").write_text(
        f'[package]\nname = "lql"\nversion = "{version}"\n',
        encoding="utf-8",
    )
    (root / "README.md").write_text(
        f"# LQL\n\n- Version: `{version}`\n\n"
        "```lql\nfrom events | where level = \"error\" | limit 10\n```\n",
        encoding="utf-8",
    )
    (root / "PLAN.md").write_text(
        "# LQL 0.1 Plan\n\n> **Status: HISTORICAL — archived 0.1 design plan.**\n",
        encoding="utf-8",
    )


class CheckDocsTests(unittest.TestCase):
    def test_valid_fixture_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _write_valid_fixture(root)
            self.assertEqual(check_docs.main(["--root", str(root)]), 0)

    def test_stale_readme_version_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _write_valid_fixture(root, version="0.5.1")
            (root / "README.md").write_text(
                "# LQL\n\n- Version: `0.4.2`\n\n"
                "```lql\nfrom events | limit 10\n```\n",
                encoding="utf-8",
            )
            errors = check_docs.check_readme_version(root, "0.5.1")
            self.assertEqual(len(errors), 1)
            self.assertIn("0.4.2", errors[0])
            self.assertEqual(check_docs.main(["--root", str(root)]), 1)

    def test_missing_plan_historical_banner_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _write_valid_fixture(root)
            (root / "PLAN.md").write_text("# LQL 0.1 Plan\n\nNo banner.\n", encoding="utf-8")
            errors = check_docs.check_plan_historical_banner(root)
            self.assertEqual(len(errors), 1)
            self.assertIn("Status: HISTORICAL", errors[0])
            self.assertEqual(check_docs.main(["--root", str(root)]), 1)

    def test_invalid_fenced_lql_block_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _write_valid_fixture(root)
            (root / "README.md").write_text(
                "# LQL\n\n- Version: `0.5.1`\n\n"
                "```lql\nfrom events | summarize countif(level = \"error\") by service\n```\n",
                encoding="utf-8",
            )
            errors = check_docs.check_readme_lql_blocks(root)
            self.assertEqual(len(errors), 1)
            self.assertIn("failed `lql check`", errors[0])
            self.assertEqual(check_docs.main(["--root", str(root)]), 1)

    def test_real_repository_passes(self) -> None:
        self.assertEqual(check_docs.main(["--root", str(SCRIPTS_DIR.parent)]), 0)


if __name__ == "__main__":
    unittest.main()

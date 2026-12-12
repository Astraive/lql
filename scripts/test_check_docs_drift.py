"""Unit tests for scripts/check_docs_drift.py (stdlib unittest, no external deps)."""

from __future__ import annotations

import shutil
import tempfile
import unittest
from pathlib import Path

import check_docs_drift

REPO_ROOT = Path(__file__).resolve().parent.parent


def copy_relevant_files(dst: Path) -> None:
    """Copy source and documentation files needed by check_docs_drift into dst."""
    files = (
        "Cargo.toml",
        "lql.yaml",
        "README.md",
        "PLAN.md",
        "src/functions.rs",
        "src/protocol.rs",
        "src/bin/lql.rs",
        "src/lib.rs",
    )
    for rel in files:
        target = dst / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(REPO_ROOT / rel, target)
    shutil.copytree(REPO_ROOT / "docs", dst / "docs")


class DocsDriftCheckTests(unittest.TestCase):
    def test_real_repository_passes(self) -> None:
        self.assertEqual(check_docs_drift.main(["--root", str(REPO_ROOT)]), 0)

    def test_stale_crate_version_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            copy_relevant_files(root)
            readme = root / "README.md"
            readme.write_text(
                readme.read_text(encoding="utf-8").replace("- Version: `0.5.1`", "- Version: `0.4.2`"),
                encoding="utf-8",
            )
            errors = check_docs_drift.run_all_checks(root)
            self.assertTrue(any("README.md" in err and "0.5.1" in err for err in errors), errors)

    def test_missing_function_catalog_entry_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            copy_relevant_files(root)
            catalog = root / "docs/function-catalog.md"
            lines = [
                line
                for line in catalog.read_text(encoding="utf-8").splitlines()
                if not line.startswith("| `sqrt` |")
            ]
            catalog.write_text("\n".join(lines) + "\n", encoding="utf-8")
            errors = check_docs_drift.run_all_checks(root)
            self.assertTrue(any("missing FUNCTION_CATALOG entry `sqrt`" in err for err in errors), errors)

    def test_extra_function_catalog_entry_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            copy_relevant_files(root)
            catalog = root / "docs/function-catalog.md"
            text = catalog.read_text(encoding="utf-8").replace(
                "<!-- END FUNCTION_CATALOG -->",
                "| `nonexistent_fn` | Exact(1) | `string` | `X` | `X` | `X` |\n<!-- END FUNCTION_CATALOG -->",
            )
            catalog.write_text(text, encoding="utf-8")
            errors = check_docs_drift.run_all_checks(root)
            self.assertTrue(any("`nonexistent_fn`" in err for err in errors), errors)

    def test_protocol_version_mismatch_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            copy_relevant_files(root)
            proto_doc = root / "docs/protocol.md"
            proto_doc.write_text(
                proto_doc.read_text(encoding="utf-8").replace(
                    "- **Protocol version:** `1`", "- **Protocol version:** `99`"
                ),
                encoding="utf-8",
            )
            errors = check_docs_drift.run_all_checks(root)
            self.assertTrue(any("docs/protocol.md" in err and "Protocol version" in err for err in errors), errors)

    def test_missing_cli_subcommand_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            copy_relevant_files(root)
            readme = root / "README.md"
            readme.write_text(
                readme.read_text(encoding="utf-8").replace("compile-ch", "compile-other"),
                encoding="utf-8",
            )
            errors = check_docs_drift.run_all_checks(root)
            self.assertTrue(any("missing CLI subcommand `compile-ch`" in err for err in errors), errors)

    def test_missing_wasm_export_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            copy_relevant_files(root)
            readme = root / "README.md"
            readme.write_text(
                readme.read_text(encoding="utf-8").replace("known_fields", "other_fn"),
                encoding="utf-8",
            )
            errors = check_docs_drift.run_all_checks(root)
            self.assertTrue(any("missing WASM export `known_fields`" in err for err in errors), errors)


if __name__ == "__main__":
    unittest.main()

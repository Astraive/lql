#!/usr/bin/env python3
"""Verify that LQL documentation stays synchronized with the Rust source contracts.

Checks performed (all offline, stdlib-only, deterministic):
1. Crate version in Cargo.toml matches lql.yaml, README.md, PLAN.md, and all
   versioned specs under docs/.
2. All six required specifications exist under docs/ (grammar, semantics,
   function-catalog, schema, policy, protocol) plus docs/README.md.
3. Every scalar function in FUNCTION_CATALOG (src/functions.rs) matches the
   documented table in docs/function-catalog.md (name, arity, return type),
   with no missing or stale entries.
4. PROTOCOL_VERSION and LANGUAGE_VERSION in src/protocol.rs match
   docs/protocol.md and docs/README.md.
5. Every CLI subcommand in src/bin/lql.rs plus --stdio, --json, and
   --database-connection are documented in README.md and docs/README.md.
6. Every #[wasm_bindgen] export in src/lib.rs is documented in README.md,
   docs/README.md, and docs/protocol.md.

Exit status is 0 when all checks pass, 1 otherwise.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent

REQUIRED_SPEC_DOCS = (
    "docs/README.md",
    "docs/grammar.md",
    "docs/semantics.md",
    "docs/function-catalog.md",
    "docs/schema.md",
    "docs/policy.md",
    "docs/protocol.md",
)

CARGO_VERSION_RE = re.compile(
    r'(?ms)^\[package\]\s.*?^version\s*=\s*"(?P<version>\d+\.\d+\.\d+)"'
)
LQL_YAML_VERSION_RE = re.compile(r"^version:\s*(?P<version>\d+\.\d+\.\d+)\s*$", re.MULTILINE)
PROTOCOL_VERSION_RE = re.compile(
    r"pub\s+const\s+PROTOCOL_VERSION:\s*u32\s*=\s*(?P<version>\d+)\s*;"
)
LANGUAGE_VERSION_RE = re.compile(
    r'pub\s+const\s+LANGUAGE_VERSION:\s*&str\s*=\s*"(?P<version>[^"]+)"\s*;'
)
FUNCTION_SIG_BLOCK_RE = re.compile(
    r"FunctionSignature\s*\{(?P<body>[^}]*)\}",
    re.MULTILINE | re.DOTALL,
)
FUNCTION_NAME_RE = re.compile(r'name:\s*"(?P<name>[^"]+)"')
FUNCTION_ARITY_RE = re.compile(r"arity:\s*Arity::(?P<arity>[A-Za-z]+\([^)]*\))")
FUNCTION_RETURNS_RE = re.compile(r"returns:\s*ReturnType::(?P<returns>[A-Za-z]+\([^)]*\))")
WASM_EXPORT_RE = re.compile(
    r"#\[wasm_bindgen\]\s*pub\s+fn\s+(?P<name>[a-zA-Z_][a-zA-Z0-9_]*)\s*\(",
    re.MULTILINE,
)


def normalize_return_type(raw: str) -> str:
    """Convert Rust ReturnType expression to the canonical doc representation."""
    fixed = re.match(r"Fixed\(ValueType::([A-Za-z]+)\)", raw)
    if fixed:
        return fixed.group(1).lower()
    arg = re.match(r"Arg\((\d+)\)", raw)
    if arg:
        return f"Arg({arg.group(1)})"
    return raw


def extract_cargo_version(root: Path) -> str:
    text = (root / "Cargo.toml").read_text(encoding="utf-8")
    match = CARGO_VERSION_RE.search(text)
    if match is None:
        raise ValueError("could not extract [package] version from Cargo.toml")
    return match.group("version")


def extract_protocol_versions(root: Path) -> tuple[int, str]:
    text = (root / "src/protocol.rs").read_text(encoding="utf-8")
    proto = PROTOCOL_VERSION_RE.search(text)
    lang = LANGUAGE_VERSION_RE.search(text)
    if proto is None or lang is None:
        raise ValueError("could not extract PROTOCOL_VERSION / LANGUAGE_VERSION from src/protocol.rs")
    return int(proto.group("version")), lang.group("version")


def extract_function_catalog(root: Path) -> list[tuple[str, str, str]]:
    text = (root / "src/functions.rs").read_text(encoding="utf-8")
    start = text.find("pub static FUNCTION_CATALOG")
    if start == -1:
        raise ValueError("FUNCTION_CATALOG not found in src/functions.rs")
    end = text.find("];", start)
    if end == -1:
        raise ValueError("unterminated FUNCTION_CATALOG in src/functions.rs")
    block = text[start:end]
    entries: list[tuple[str, str, str]] = []
    for match in FUNCTION_SIG_BLOCK_RE.finditer(block):
        body = match.group("body")
        name_m = FUNCTION_NAME_RE.search(body)
        arity_m = FUNCTION_ARITY_RE.search(body)
        returns_m = FUNCTION_RETURNS_RE.search(body)
        if name_m is None or arity_m is None or returns_m is None:
            raise ValueError(f"incomplete FunctionSignature in FUNCTION_CATALOG: {body!r}")
        entries.append(
            (
                name_m.group("name"),
                arity_m.group("arity"),
                normalize_return_type(returns_m.group("returns")),
            )
        )
    if not entries:
        raise ValueError("no FunctionSignature entries parsed from FUNCTION_CATALOG")
    return entries


def extract_cli_subcommands(root: Path) -> list[str]:
    text = (root / "src/bin/lql.rs").read_text(encoding="utf-8")
    match = re.search(r"match\s+command\s*\{(?P<body>.*?)^\s*\}", text, re.MULTILINE | re.DOTALL)
    if match is None:
        raise ValueError("could not locate 'match command' in src/bin/lql.rs")
    body = match.group("body")
    subcommands: list[str] = []
    for line in body.splitlines():
        if "=>" not in line:
            continue
        arm = line.split("=>", 1)[0]
        for name in re.findall(r'"([a-z0-9-]+)"', arm):
            if name not in subcommands:
                subcommands.append(name)
    if not subcommands:
        raise ValueError("no CLI subcommands parsed from src/bin/lql.rs")
    return subcommands


def extract_wasm_exports(root: Path) -> list[str]:
    text = (root / "src/lib.rs").read_text(encoding="utf-8")
    exports = [match.group("name") for match in WASM_EXPORT_RE.finditer(text)]
    if not exports:
        raise ValueError("no #[wasm_bindgen] exports parsed from src/lib.rs")
    return exports


def check_versions(root: Path, version: str) -> list[str]:
    errors: list[str] = []

    lql_yaml = root / "lql.yaml"
    if lql_yaml.is_file():
        yaml_match = LQL_YAML_VERSION_RE.search(lql_yaml.read_text(encoding="utf-8"))
        if yaml_match is None or yaml_match.group("version") != version:
            found = yaml_match.group("version") if yaml_match else "missing"
            errors.append(f"lql.yaml: version {found!r} does not match Cargo.toml {version!r}")

    readme_path = root / "README.md"
    if not readme_path.is_file():
        errors.append("README.md: file is missing")
    else:
        readme_text = readme_path.read_text(encoding="utf-8")
        if f"- Version: `{version}`" not in readme_text:
            errors.append(f"README.md: missing current release version `- Version: `{version}``")

    plan_path = root / "PLAN.md"
    if not plan_path.is_file():
        errors.append("PLAN.md: file is missing")
    else:
        plan_text = plan_path.read_text(encoding="utf-8")
        if f"`{version}`" not in plan_text:
            errors.append(f"PLAN.md: does not reference shipped crate version `{version}`")

    for rel in REQUIRED_SPEC_DOCS:
        path = root / rel
        if not path.is_file():
            errors.append(f"{rel}: required specification document is missing")
            continue
        text = path.read_text(encoding="utf-8")
        expected_header = f"- **Crate version:** `{version}`"
        if expected_header not in text:
            errors.append(f"{rel}: missing version header `{expected_header}`")

    return errors


def check_function_catalog_doc(root: Path) -> list[str]:
    errors: list[str] = []
    expected = extract_function_catalog(root)
    doc_path = root / "docs/function-catalog.md"
    if not doc_path.is_file():
        return ["docs/function-catalog.md: file is missing"]

    text = doc_path.read_text(encoding="utf-8")
    begin = "<!-- BEGIN FUNCTION_CATALOG -->"
    end = "<!-- END FUNCTION_CATALOG -->"
    if begin not in text or end not in text:
        return ["docs/function-catalog.md: missing BEGIN/END FUNCTION_CATALOG markers"]

    section = text.split(begin, 1)[1].split(end, 1)[0]
    documented: list[tuple[str, str, str]] = []
    for line in section.splitlines():
        stripped = line.strip()
        if not stripped.startswith("| `"):
            continue
        cells = [cell.strip() for cell in stripped.strip("|").split("|")]
        if len(cells) < 3:
            continue
        name = cells[0].strip("`")
        arity = cells[1].strip("`")
        returns = cells[2].strip("`")
        documented.append((name, arity, returns))

    expected_map = {name: (arity, returns) for name, arity, returns in expected}
    documented_map = {name: (arity, returns) for name, arity, returns in documented}

    for name, (arity, returns) in expected_map.items():
        if name not in documented_map:
            errors.append(
                f"docs/function-catalog.md: missing FUNCTION_CATALOG entry `{name}` ({arity} -> {returns})"
            )
        elif documented_map[name] != (arity, returns):
            doc_arity, doc_returns = documented_map[name]
            errors.append(
                f"docs/function-catalog.md: entry `{name}` has ({doc_arity} -> {doc_returns}), "
                f"expected ({arity} -> {returns}) from src/functions.rs"
            )

    for name in documented_map:
        if name not in expected_map:
            errors.append(
                f"docs/function-catalog.md: documented function `{name}` is not in FUNCTION_CATALOG"
            )

    return errors


def check_protocol_doc(root: Path) -> list[str]:
    errors: list[str] = []
    protocol_version, language_version = extract_protocol_versions(root)

    for rel in ("docs/protocol.md", "docs/README.md"):
        path = root / rel
        if not path.is_file():
            errors.append(f"{rel}: file is missing")
            continue
        text = path.read_text(encoding="utf-8")
        if f"- **Protocol version:** `{protocol_version}`" not in text:
            errors.append(
                f"{rel}: missing protocol version `- **Protocol version:** `{protocol_version}``"
            )
        if f"- **Language version:** `{language_version}`" not in text:
            errors.append(
                f"{rel}: missing language version `- **Language version:** `{language_version}``"
            )

    return errors


def check_cli_docs(root: Path) -> list[str]:
    errors: list[str] = []
    subcommands = extract_cli_subcommands(root)
    required_flags = ("--stdio", "--json", "--database-connection")

    for rel in ("README.md", "docs/README.md"):
        path = root / rel
        if not path.is_file():
            errors.append(f"{rel}: file is missing")
            continue
        text = path.read_text(encoding="utf-8")
        for cmd in subcommands:
            if not re.search(rf"\b{re.escape(cmd)}\b", text):
                errors.append(f"{rel}: missing CLI subcommand `{cmd}` from src/bin/lql.rs")
        for flag in required_flags:
            if flag not in text:
                errors.append(f"{rel}: missing CLI flag `{flag}`")

    return errors


def check_wasm_docs(root: Path) -> list[str]:
    errors: list[str] = []
    exports = extract_wasm_exports(root)

    for rel in ("README.md", "docs/README.md", "docs/protocol.md"):
        path = root / rel
        if not path.is_file():
            errors.append(f"{rel}: file is missing")
            continue
        text = path.read_text(encoding="utf-8")
        for export in exports:
            if f"`{export}" not in text:
                errors.append(f"{rel}: missing WASM export `{export}` from src/lib.rs")

    return errors


def run_all_checks(root: Path) -> list[str]:
    version = extract_cargo_version(root)
    errors: list[str] = []
    errors.extend(check_versions(root, version))
    errors.extend(check_function_catalog_doc(root))
    errors.extend(check_protocol_doc(root))
    errors.extend(check_cli_docs(root))
    errors.extend(check_wasm_docs(root))
    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--root",
        type=Path,
        default=REPO_ROOT,
        help="repository root (default: parent of scripts/)",
    )
    args = parser.parse_args(argv)

    try:
        errors = run_all_checks(args.root)
    except (OSError, ValueError) as exc:
        print(f"FAIL: docs drift check error: {exc}")
        return 1

    if errors:
        print("FAIL: LQL documentation drift detected:")
        for error in errors:
            print(f"  - {error}")
        return 1

    version = extract_cargo_version(args.root)
    proto_v, lang_v = extract_protocol_versions(args.root)
    print(
        f"OK: docs/ and README.md match lql {version} "
        f"(language {lang_v}, protocol {proto_v})"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())

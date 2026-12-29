#!/usr/bin/env python3
"""Keep environment-flag parsing inside src/env.rs and scripts/_env.py (ENV-05).

Ported from forge-ci/soldr `.github/scripts/env_flag_boundary.py`.
Every boolean environment switch must use the single canonical parser:
- Rust: `crate::env::{parse_flag_str, env_flag, flag_from_os, is_on_value, is_off_value}`
- Python: `scripts._env.{flag, parse_flag, is_on_value, is_off_value}`

Zero-tolerance: fails on any hand-rolled Rust alternation (`"1" | "true"`,
`"0" | "false"`, etc.) or Python spelling set / direct env == "true"/"false"
comparison outside the definition sites.
"""

from __future__ import annotations

import argparse
import ast
import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RUST_DEFINITION_SITE = "src/env.rs"
PYTHON_DEFINITION_SITE = "scripts/_env.py"
RUST_EXEMPT = frozenset({RUST_DEFINITION_SITE})
PYTHON_EXEMPT = frozenset({PYTHON_DEFINITION_SITE, "scripts/env_flag_boundary.py"})
PYTHON_SCOPE = ("scripts/",)

PYTHON_ON_SPELLINGS = frozenset({"1", "true", "yes", "on"})
PYTHON_OFF_SPELLINGS = frozenset({"0", "false", "no", "off"})
PYTHON_OK_RE = re.compile(r"#\s*env-flag-ok:\s*(\S.*)$")

ON_PAIRS = ('"1"|"true"', '"true"|"1"', '"true"|"yes"', '"yes"|"on"', '"true"|"on"', '"on"|"yes"')
OFF_PAIRS = (
    '""|"0"',
    '"0"|"false"',
    '"false"|"0"',
    '"false"|"no"',
    '"no"|"off"',
    '"off"|"0"',
    '"off"|"no"',
)


def strip_line_comments(source: str) -> str:
    """Drop `//` comments so prose naming the spellings does not count."""
    return "\n".join(line.split("//", 1)[0] for line in source.splitlines())


def hand_rolled_rust_flag_sets(source: str) -> list[str]:
    """Alternations that look like a copied Rust boolean flag parser."""
    compact = "".join(strip_line_comments(source).split())
    found: list[str] = []
    for label, pairs in (("on", ON_PAIRS), ("off", OFF_PAIRS)):
        hits = [pair for pair in pairs if pair in compact]
        if hits:
            found.append(f"{label}-spelling alternation {', '.join(hits)} written locally")
    return found


@dataclass(frozen=True)
class RustBoundaryViolation:
    path: str
    details: tuple[str, ...]


@dataclass(frozen=True)
class PythonFlagFinding:
    line: int
    detail: str


def rust_in_scope(rel_path: str) -> bool:
    return rel_path.startswith("src/") and rel_path.endswith(".rs") and rel_path not in RUST_EXEMPT


def _is_env_read_expr(node: ast.AST) -> bool:
    cur = node
    while isinstance(cur, ast.Call) and isinstance(cur.func, ast.Attribute):
        if cur.func.attr in ("strip", "lower", "casefold", "upper") and not cur.args:
            cur = cur.func.value
            continue
        if (
            cur.func.attr in ("get", "get_str", "require")
            and isinstance(cur.func.value, ast.Name)
            and cur.func.value.id in ("_env", "env", "environ")
        ):
            return True
        return False
    return False


def _is_bool_literal_str(node: ast.AST) -> bool:
    return (
        isinstance(node, ast.Constant)
        and isinstance(node.value, str)
        and node.value.strip().lower() in ("true", "false")
    )


def _inspect_python_node(node: ast.AST) -> list[PythonFlagFinding]:
    if isinstance(node, (ast.Set, ast.Tuple, ast.List)):
        strs = {
            elt.value.strip().lower()
            for elt in node.elts
            if isinstance(elt, ast.Constant) and isinstance(elt.value, str)
        }
        if len(strs & PYTHON_ON_SPELLINGS) >= 2:
            return [PythonFlagFinding(node.lineno, "hand-rolled on-spelling set")]
        if len(strs & PYTHON_OFF_SPELLINGS) >= 2:
            return [PythonFlagFinding(node.lineno, "hand-rolled off-spelling set")]
        return []
    if isinstance(node, ast.Compare):
        hits: list[PythonFlagFinding] = []
        left = node.left
        for op, right in zip(node.ops, node.comparators, strict=True):
            if isinstance(op, (ast.Eq, ast.NotEq)) and (
                (_is_env_read_expr(left) and _is_bool_literal_str(right))
                or (_is_env_read_expr(right) and _is_bool_literal_str(left))
            ):
                hits.append(
                    PythonFlagFinding(node.lineno, "direct env == 'true'/'false' comparison")
                )
            left = right
        return hits
    return []


def python_hand_rolled_flag_sets(source: str) -> list[PythonFlagFinding]:
    """Find hand-rolled boolean env-flag parsers in Python source."""
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return []
    lines = source.splitlines()
    findings: list[PythonFlagFinding] = []
    seen: set[PythonFlagFinding] = set()
    for node in ast.walk(tree):
        end_lineno = getattr(node, "end_lineno", None)
        for finding in _inspect_python_node(node):
            stop = end_lineno if isinstance(end_lineno, int) else finding.line
            span = lines[max(0, finding.line - 1) : min(len(lines), stop)]
            if any(PYTHON_OK_RE.search(line) for line in span):
                continue
            if finding not in seen:
                seen.add(finding)
                findings.append(finding)
    return sorted(findings, key=lambda item: (item.line, item.detail))


def python_in_scope(rel_path: str) -> bool:
    if not rel_path.endswith(".py") or rel_path in PYTHON_EXEMPT:
        return False
    if not rel_path.startswith(PYTHON_SCOPE):
        return False
    parts = Path(rel_path).parts
    if "fixtures" in parts:
        return False
    name = Path(rel_path).name
    return not (name.startswith("test_") or name.endswith("_test.py"))


def _ls_files(root: Path) -> list[str]:
    result = subprocess.run(
        ["git", "-C", str(root), "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        check=True,
        capture_output=True,
    )
    return sorted(
        {raw.decode("utf-8", errors="replace") for raw in result.stdout.split(b"\0") if raw}
    )


def scan_rust(root: Path = ROOT) -> list[RustBoundaryViolation]:
    found: list[RustBoundaryViolation] = []
    for rel in _ls_files(root):
        if not rust_in_scope(rel):
            continue
        full = root / rel
        if not full.is_file():
            continue
        details = hand_rolled_rust_flag_sets(full.read_text(encoding="utf-8", errors="replace"))
        if details:
            found.append(RustBoundaryViolation(path=rel, details=tuple(details)))
    return found


def scan_python(root: Path = ROOT) -> dict[str, list[PythonFlagFinding]]:
    found: dict[str, list[PythonFlagFinding]] = {}
    for rel in _ls_files(root):
        if not python_in_scope(rel):
            continue
        full = root / rel
        if not full.is_file():
            continue
        hits = python_hand_rolled_flag_sets(full.read_text(encoding="utf-8", errors="replace"))
        if hits:
            found[rel] = hits
    return found


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument(
        "--report-python", action="store_true", help="print Python env-flag findings and exit 0"
    )
    args = parser.parse_args(argv)

    py_found = scan_python(ROOT)
    if args.report_python:
        for path, hits in sorted(py_found.items()):
            for hit in hits:
                print(f"{path}:{hit.line}: {hit.detail}")
        return 0

    rust_found = scan_rust(ROOT)
    if rust_found or py_found:
        print("env-flag boundary failed:", file=sys.stderr)
        for violation in rust_found:
            for detail in violation.details:
                print(
                    f"  {violation.path}: hand-rolled Rust env-flag parsing: {detail}. "
                    "Use `crate::env::{parse_flag_str, env_flag, flag_from_os, is_on_value, is_off_value}`.",
                    file=sys.stderr,
                )
        for path, hits in sorted(py_found.items()):
            for hit in hits:
                print(
                    f"  {path}:{hit.line}: hand-rolled Python env-flag parsing: {hit.detail}. "
                    "Use `scripts._env.{flag, parse_flag, is_on_value, is_off_value}`.",
                    file=sys.stderr,
                )
        return 1
    print("env-flag boundary: zero Rust violations; zero Python violations")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

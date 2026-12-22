#!/usr/bin/env python3
"""Check repository documentation links, paths, and retired terminology."""

from __future__ import annotations

from collections.abc import Iterator
import glob
import os
import re
import sys
from pathlib import Path
from urllib.parse import unquote


ROOT = Path(__file__).resolve().parent.parent

ACTIVE_DOCS = {
    ROOT / "README.md",
    ROOT / "AGENTS.md",
    ROOT / "ARCHITECTURE.md",
    ROOT / "docs/README.md",
    ROOT / "docs/ci.md",
    ROOT / "docs/operations.md",
    ROOT / "docs/self-hosting.md",
    ROOT / "docs/images/README.md",
    ROOT / "packages/sdk-ts/README.md",
    ROOT / ".agents/skills/release/SKILL.md",
    ROOT / ".agents/skills/distributed-smoke/SKILL.md",
}

RETIRED_PATHS = (
    "docs/design-docs/",
    "docs/exec-plans/",
    "docs/product-specs/",
    "qa/",
    "docs/benchmarks/",
    "docs/generated/",
    "docs/hosting-on-exe.md",
    "docs/publish-improvements.md",
    "docs/decision-ledger.md",
    "docs/reliability.md",
    "docs/testing.md",
)

RETIRED_TERMS = {
    "Cap'n Proto": re.compile(r"cap(?:'|’)?n proto|capnp", re.IGNORECASE),
    "line-JSON": re.compile(r"line[- ]json", re.IGNORECASE),
    "raw TCP": re.compile(r"raw tcp", re.IGNORECASE),
    "slice-number planning": re.compile(r"\bslice\s*\d+", re.IGNORECASE),
    "Forge v2": re.compile(r"\bforge\s+v2\b", re.IGNORECASE),
    "Storage v2": re.compile(r"\bstorage\s+v2\b", re.IGNORECASE),
    "WAL v2": re.compile(r"\bwal\s+v2\b", re.IGNORECASE),
    "legacy jj versions": re.compile(r"\b0\.(?:38|45)\.1?\b"),
    "legacy hosted forge address": re.compile(
        r"tandem\.land/(?!install\.sh\b|docs(?:/|\b)|architecture\b)", re.IGNORECASE
    ),
    "legacy bearer/admin/workspace tokens": re.compile(
        r"\b(?:bearer|admin|workspace)\s+tokens?\b", re.IGNORECASE
    ),
}

MARKDOWN_LINK = re.compile(r"!?\[[^\]]*\]\(([^)]+)\)")
INLINE_CODE = re.compile(r"`([^`\n]+)`")
REPO_PATH_START = re.compile(
    r"^(?:\.agents/|\.github/|benches/|crates/|deploy/|docs/|packages/|scripts/|skills/|src/|tests/|testing/|"
    r"AGENTS\.md$|ARCHITECTURE\.md$|Cargo\.toml$|README\.md$)"
)


def source_files() -> Iterator[Path]:
    # Actions and source archives have no jj workspace. Prune build outputs
    # before descending so local builds don't affect the result.
    ignored = {".git", ".jj", ".fp", ".venv", "target", "node_modules", "opensrc"}
    for directory, dirs, names in os.walk(ROOT):
        dirs[:] = [name for name in dirs if name not in ignored]
        for name in names:
            path = Path(directory) / name
            if not path.is_symlink() and path.is_file():
                yield path


def markdown_files() -> list[Path]:
    return sorted(path for path in source_files() if path.suffix == ".md")


def local_target(raw: str) -> str | None:
    raw = raw.strip()
    if raw.startswith("<") and raw.endswith(">"):
        raw = raw[1:-1]
    else:
        raw = raw.split(maxsplit=1)[0]
    if re.match(r"^(?:[a-z][a-z0-9+.-]*:|#)", raw, re.IGNORECASE):
        return None
    return unquote(raw.split("#", 1)[0].split("?", 1)[0])


def check_links(errors: list[str]) -> None:
    for document in markdown_files():
        for match in MARKDOWN_LINK.finditer(document.read_text()):
            target = local_target(match.group(1))
            if not target:
                continue
            resolved = (document.parent / target).resolve()
            if not resolved.exists():
                errors.append(
                    f"{document.relative_to(ROOT)}: broken local link {match.group(1)!r}"
                )


def path_exists(document: Path, token: str) -> bool:
    token = token.rstrip(".,;:")
    if "::" in token:
        token = token.split("::", 1)[0]
    candidates = [ROOT / token, document.parent / token]
    if any(char in token for char in "*?["):
        return any(glob.glob(str(candidate)) for candidate in candidates)
    return any(candidate.exists() for candidate in candidates)


def check_inline_paths(errors: list[str]) -> None:
    for document in ACTIVE_DOCS:
        if not document.exists():
            errors.append(f"missing active document: {document.relative_to(ROOT)}")
            continue
        for code in INLINE_CODE.findall(document.read_text()):
            token = code.strip()
            if " " in token or not REPO_PATH_START.match(token):
                continue
            if not path_exists(document, token):
                errors.append(
                    f"{document.relative_to(ROOT)}: reference to missing repo path {token!r}"
                )


def check_retired_paths(errors: list[str]) -> None:
    for path in source_files():
        if path.resolve() == Path(__file__).resolve():
            continue
        if path.suffix not in {".md", ".rs", ".toml", ".yaml", ".yml", ".sh", ".py"}:
            continue
        text = path.read_text(errors="replace")
        for retired in RETIRED_PATHS:
            if retired in text:
                errors.append(
                    f"{path.relative_to(ROOT)}: references deleted path prefix {retired!r}"
                )


def check_retired_terms(errors: list[str]) -> None:
    for document in ACTIVE_DOCS:
        if not document.exists():
            continue
        text = document.read_text()
        for label, pattern in RETIRED_TERMS.items():
            if pattern.search(text):
                errors.append(
                    f"{document.relative_to(ROOT)}: retired active-doc terminology: {label}"
                )


def main() -> int:
    errors: list[str] = []

    check_links(errors)
    check_inline_paths(errors)
    check_retired_paths(errors)
    check_retired_terms(errors)

    if errors:
        for error in errors:
            print(f"ERROR: {error}", file=sys.stderr)
        return 1

    print(f"documentation checks passed ({len(markdown_files())} Markdown files)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

#!/usr/bin/env python3
"""check-docs.py — documentation consistency gate for thinkseek/spawn.

Python 3 standard library only. Run from the repository root::

    python3 -I scripts/check-docs.py

The exit code is 0 when every check passes and 1 when any finding is printed.
An optional ``--root DIR`` points the checker at a scratch fixture (used by
``scripts/test-check-docs.sh``); the default root is the repository root
inferred from this file's location (``<root>/scripts/check-docs.py``).

Checks
------
1. Relative Markdown links in ``README.md``, ``README.zh-CN.md``,
   ``docs/**/*.md`` and ``deploy/**/*.md``. Fenced code blocks (``` and
   ~~~), inline code spans and URI schemes (``http:``, ``https:``,
   ``mailto:``, ``t3-thread:``, ...) are ignored. Broken paths are reported
   as ``file:line: target``.
2. Internal ``#anchor`` links against GitHub-compatible heading slugs. The
   slugger keeps Unicode letters/numbers/marks (so CJK headings slug to
   themselves), lower-cases, drops punctuation and turns whitespace into
   hyphens, with GitHub's duplicate-heading ``-1``/``-2`` suffixes.
3. Heading-structure parity between ``README.md`` and
   ``README.zh-CN.md``: identical heading count and level sequence
   (the contract established by PR #412).
4. Every ``sha256sum``-style ``<64-hex>  <path>`` line embedded in
   ``deploy/systemd/README.md`` is verified against the repository-root
   relative paths the fence actually uses.
5. Checksums referenced from ``web/THIRD_PARTY_NOTICES.md``: inline
   ``sha256sum`` lines (paths relative to ``web/``) and every referenced
   ``*.sha256`` manifest (entries resolved relative to that manifest's
   directory, as ``sha256sum -c`` does).
6. ``crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256`` against its
   fixture files.
7. Fast structural validation of ``docs/feature-map/registry.json``:
   valid JSON, unique feature IDs, no ``*``/``?`` globs in file lists,
   no absolute/``..`` paths, and every listed file (and provenance
   test/artifact path) exists on disk.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
import unicodedata
from pathlib import Path
from urllib.parse import unquote

# ---------------------------------------------------------------------------
# Small helpers
# ---------------------------------------------------------------------------

HEX64_RE = re.compile(r"^[0-9a-fA-F]{64}$")
# A sha256sum line: 64 hex chars, whitespace, optional binary marker '*',
# then the file name. Anchored at column 0 so prose hashes embedded in
# sentences (e.g. "(`session-backup.sh` (a243...," ) are never treated as
# manifest entries.
SHA_LINE_RE = re.compile(
    r"^(?P<hash>[0-9a-fA-F]{64})[ \t]+(?P<binary>\*?)(?P<path>[^ \t*].*?)[ \t]*$"
)
FENCE_RE = re.compile(r"^ {0,3}(?P<marker>`{3,}|~{3,})(?P<info>.*)$")
ATX_HEADING_RE = re.compile(r"^(?P<hashes>#{1,6})[ \t]+(?P<text>.+?)[ \t]*#*[ \t]*$")
# Inline link: [label](destination). Images share the same shape and are
# checked too (their target is a relative asset path).
LINK_RE = re.compile(r"\[(?P<label>[^\]\n]*)\]\((?P<dest>[^)\n]+)\)")
INLINE_CODE_RE = re.compile(r"`+[^`\n]*?`+")
SCHEME_RE = re.compile(r"^[A-Za-z][A-Za-z0-9+.-]*:")
SHA_MANIFEST_REF_RE = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_./-]*\.sha256")
PATH_LIKE_RE = re.compile(r"[\\/]|\.[A-Za-z0-9]{1,8}$")
# Explicit heading identifiers (Markdown attribute extension), e.g.
# ``### Systemic Auto-GC (...) {#systemic-auto-gc}``. When present the
# author-declared id is a valid anchor in addition to the generated slug.
EXPLICIT_HEADING_ID_RE = re.compile(r"\{#([A-Za-z0-9][A-Za-z0-9_-]*)\}")


class Report:
    """Collects ``file:line: message`` findings and simple counters."""

    def __init__(self, root: Path) -> None:
        self.root = root
        self.errors: list[str] = []
        self.md_files = 0
        self.links_checked = 0
        self.anchors_checked = 0
        self.checksums_verified = 0
        self.features = 0
        self.registry_file_refs = 0

    def rel(self, path: Path) -> str:
        try:
            return path.resolve().relative_to(self.root.resolve()).as_posix()
        except ValueError:
            return path.as_posix()

    def fail(self, path: Path | str, line: int, message: str) -> None:
        location = path if isinstance(path, str) else self.rel(path)
        self.errors.append(f"{location}:{line}: {message}")


def line_number_of(text: str, needle: str, start: int = 0) -> int:
    """1-based line number of ``needle`` at/after character offset ``start``."""
    idx = text.find(needle, start)
    if idx < 0:
        return 1
    return text.count("\n", 0, idx) + 1


def read_text(path: Path) -> str:
    return path.read_text(encoding="utf-8")


# ---------------------------------------------------------------------------
# GitHub-compatible heading slugs (ASCII + CJK)
# ---------------------------------------------------------------------------

def slugify_heading(text: str, used: set[str]) -> str:
    """Return the GitHub anchor slug for a heading.

    Mirrors the GitHub slugger behaviour used by github.com rendering:
    lower-case, drop inline Markdown decoration to its visible text, keep
    Unicode letters/numbers/combining marks plus ``-``/``_``/whitespace,
    drop every other punctuation character, collapse whitespace runs to
    single hyphens, and suffix duplicate slugs with ``-1``, ``-2``, ...
    CJK ideographs are Unicode letters and are therefore preserved.
    """
    slug = text.strip().lower()
    # Inline code keeps its content (backticks are decoration).
    slug = re.sub(r"`+([^`]+?)`+", r"\1", slug)
    # Images and links contribute their visible label.
    slug = re.sub(r"!\[([^\]]*)\]\([^)]*\)", r"\1", slug)
    slug = re.sub(r"\[([^\]]+)\]\([^)]*\)", r"\1", slug)
    # Raw HTML tags are removed.
    slug = re.sub(r"<[^>]+>", "", slug)

    kept: list[str] = []
    for ch in slug:
        if ch == "-" or ch == "_" or ch.isspace():
            kept.append(ch)
            continue
        category = unicodedata.category(ch)
        if category[0] in ("L", "N", "M"):  # letters (incl. CJK), numbers, marks
            kept.append(ch)
        # Everything else (punctuation/symbols) is dropped.
    slug = "".join(kept).strip()
    slug = re.sub(r"\s+", "-", slug)

    base = slug
    suffix = 1
    while slug in used:
        slug = f"{base}-{suffix}"
        suffix += 1
    used.add(slug)
    return slug


def parse_headings(text: str) -> list[tuple[int, int, str]]:
    """Return ``(level, line_number, raw_text)`` for ATX headings outside fences."""
    headings: list[tuple[int, int, str]] = []
    in_fence = False
    fence_char = ""
    fence_len = 0
    for lineno, raw_line in enumerate(text.splitlines(), start=1):
        fence = FENCE_RE.match(raw_line)
        if fence:
            marker = fence.group("marker")
            ch = marker[0]
            length = len(marker)
            if not in_fence:
                in_fence = True
                fence_char = ch
                fence_len = length
                continue
            if ch == fence_char and length >= fence_len and not fence.group("info").strip():
                in_fence = False
                fence_char = ""
                fence_len = 0
                continue
        if in_fence:
            continue
        heading = ATX_HEADING_RE.match(raw_line)
        if heading:
            headings.append(
                (len(heading.group("hashes")), lineno, heading.group("text"))
            )
    return headings


def heading_slug_set(text: str) -> set[str]:
    used: set[str] = set()
    slugs: set[str] = set()
    for _level, _line, heading_text in parse_headings(text):
        slugs.add(slugify_heading(heading_text, used))
        # Author-declared ``{#custom-id}`` anchors are authoritative.
        for explicit in EXPLICIT_HEADING_ID_RE.findall(heading_text):
            slugs.add(explicit)
    return slugs


# ---------------------------------------------------------------------------
# Markdown link checking
# ---------------------------------------------------------------------------

def mask_inline_code(line: str) -> str:
    """Replace inline code spans with spaces (same length) so links inside
    backticks are not extracted."""
    return INLINE_CODE_RE.sub(lambda m: " " * len(m.group(0)), line)


def split_destination(raw_dest: str) -> str:
    dest = raw_dest.strip()
    if dest.startswith("<"):
        end = dest.find(">")
        if end != -1:
            dest = dest[1:end] + dest[end + 1 :]
    # A destination may carry a title: path "title" / path 'title' / path (title).
    tokens = dest.split()
    if tokens:
        dest = tokens[0]
    if len(dest) >= 2 and dest[0] == dest[-1] and dest[0] in ("'", '"'):
        dest = dest[1:-1]
    return dest


def check_markdown_file(md_path: Path, root: Path, report: Report, slug_cache: dict[Path, set[str]]) -> None:
    text = read_text(md_path)
    report.md_files += 1

    def slugs_for(target: Path) -> set[str]:
        resolved = target.resolve()
        if resolved not in slug_cache:
            try:
                slug_cache[resolved] = heading_slug_set(read_text(resolved))
            except OSError:
                slug_cache[resolved] = set()
        return slug_cache[resolved]

    in_fence = False
    fence_char = ""
    fence_len = 0
    for lineno, raw_line in enumerate(text.splitlines(), start=1):
        fence = FENCE_RE.match(raw_line)
        if fence:
            marker = fence.group("marker")
            ch = marker[0]
            length = len(marker)
            if not in_fence:
                in_fence = True
                fence_char = ch
                fence_len = length
                continue
            if ch == fence_char and length >= fence_len and not fence.group("info").strip():
                in_fence = False
                fence_char = ""
                fence_len = 0
                continue
        if in_fence:
            continue

        line = mask_inline_code(raw_line)
        for match in LINK_RE.finditer(line):
            dest = split_destination(match.group("dest"))
            if not dest:
                continue
            # URI schemes (http://, https://, mailto:, t3-thread://, ...).
            if SCHEME_RE.match(dest):
                continue

            path_part, has_fragment, fragment = dest.partition("#")
            if not has_fragment:
                fragment = ""

            if path_part == "":
                # Pure in-page anchor.
                report.links_checked += 1
                report.anchors_checked += 1
                slugs = slugs_for(md_path)
                wanted = unquote(fragment)
                if wanted not in slugs:
                    report.fail(
                        md_path,
                        lineno,
                        f"broken anchor {dest!r}: no heading slug {wanted!r} in {report.rel(md_path)}",
                    )
                continue

            rel_path = unquote(path_part)
            target = (md_path.parent / rel_path).resolve()
            report.links_checked += 1
            if not target.exists():
                report.fail(
                    md_path,
                    lineno,
                    f"broken relative link target: {dest} (resolved {target})",
                )
                continue

            if fragment:
                report.anchors_checked += 1
                wanted = unquote(fragment)
                if target.is_file() and target.suffix.lower() == ".md":
                    slugs = slugs_for(target)
                    if wanted not in slugs:
                        report.fail(
                            md_path,
                            lineno,
                            f"broken anchor {dest!r}: no heading slug {wanted!r} in {report.rel(target)}",
                        )
                # Anchors on non-Markdown targets (e.g. file#L12) are out of scope.


def check_readme_parity(root: Path, report: Report) -> None:
    en = root / "README.md"
    zh = root / "README.zh-CN.md"
    if not en.is_file() or not zh.is_file():
        report.fail("README.md", 1, "README.md or README.zh-CN.md is missing")
        return
    en_heads = parse_headings(read_text(en))
    zh_heads = parse_headings(read_text(zh))
    en_levels = [level for level, _line, _text in en_heads]
    zh_levels = [level for level, _line, _text in zh_heads]
    if en_levels == zh_levels and len(en_heads) == len(zh_heads):
        return

    first_bad_line = en_heads[-1][1] if en_heads else 1
    for idx in range(max(len(en_heads), len(zh_heads))):
        en_level = en_heads[idx][0] if idx < len(en_heads) else None
        zh_level = zh_heads[idx][0] if idx < len(zh_heads) else None
        if en_level != zh_level:
            first_bad_line = en_heads[idx][1] if idx < len(en_heads) else (
                zh_heads[idx][1] if idx < len(zh_heads) else 1
            )
            break
    report.fail(
        en,
        first_bad_line,
        "heading structure mismatch with README.zh-CN.md "
        f"(same count and level sequence required): EN {en_levels} ({len(en_heads)} headings) "
        f"vs ZH {zh_levels} ({len(zh_heads)} headings)",
    )


# ---------------------------------------------------------------------------
# SHA-256 manifest verification
# ---------------------------------------------------------------------------

def verify_sha_lines(
    manifest_path: Path,
    text: str,
    base_dir: Path,
    report: Report,
) -> int:
    """Verify every sha256sum-style line in ``text``.

    Paths are resolved against ``base_dir``. Returns the number of entries
    that matched a well-formed line and were hashed.
    """
    matched = 0
    for lineno, raw_line in enumerate(text.splitlines(), start=1):
        match = SHA_LINE_RE.match(raw_line)
        if not match:
            continue
        expected = match.group("hash").lower()
        rel = match.group("path").strip()
        if not HEX64_RE.fullmatch(expected):  # pragma: no cover - regex guarantees
            continue
        matched += 1
        target = base_dir / rel
        if not target.is_file():
            report.fail(
                manifest_path,
                lineno,
                f"checksum target missing: {rel} (expected sha256 {expected[:12]}...)",
            )
            continue
        actual = hashlib.sha256(target.read_bytes()).hexdigest()
        report.checksums_verified += 1
        if actual != expected:
            report.fail(
                manifest_path,
                lineno,
                f"sha256 mismatch for {rel}: embedded {expected} but file is {actual}",
            )
    return matched


def check_checksums(root: Path, report: Report) -> None:
    # 1) deploy/systemd/README.md: the reviewed-files fence uses paths that
    #    are relative to the repository root (deploy/..., deploy/systemd/...).
    systemd_readme = root / "deploy" / "systemd" / "README.md"
    if systemd_readme.is_file():
        verify_sha_lines(systemd_readme, read_text(systemd_readme), root, report)
    else:
        report.fail("deploy/systemd/README.md", 1, "file missing")

    # 2) web/THIRD_PARTY_NOTICES.md: inline entries (web-relative) plus the
    #    *.sha256 manifests the notice points at (entries relative to the
    #    manifest directory, matching `sha256sum -c`).
    notices = root / "web" / "THIRD_PARTY_NOTICES.md"
    web_dir = root / "web"
    if notices.is_file():
        notices_text = read_text(notices)
        verify_sha_lines(notices, notices_text, web_dir, report)
        refs = sorted(set(SHA_MANIFEST_REF_RE.findall(notices_text)))
        for ref in refs:
            manifest = web_dir / ref
            if not manifest.is_file():
                line = line_number_of(notices_text, ref)
                report.fail(
                    notices,
                    line,
                    f"referenced checksum manifest does not exist under web/: {ref}",
                )
                continue
            verify_sha_lines(manifest, read_text(manifest), manifest.parent, report)
    else:
        report.fail("web/THIRD_PARTY_NOTICES.md", 1, "file missing")

    # 3) The spawn-ipc-v1 fixture manifest (bare file names, manifest dir).
    ipc_manifest = (
        root
        / "crates"
        / "spawn-core"
        / "testdata"
        / "spawn-ipc-v1"
        / "MANIFEST.sha256"
    )
    if ipc_manifest.is_file():
        verify_sha_lines(ipc_manifest, read_text(ipc_manifest), ipc_manifest.parent, report)
    else:
        report.fail(
            f"crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256",
            1,
            "file missing",
        )


# ---------------------------------------------------------------------------
# Registry structural validation
# ---------------------------------------------------------------------------

def check_registry(root: Path, report: Report) -> None:
    registry_path = root / "docs" / "feature-map" / "registry.json"
    rel_registry = "docs/feature-map/registry.json"
    if not registry_path.is_file():
        report.fail(rel_registry, 1, "registry.json missing")
        return

    raw = read_text(registry_path)
    try:
        data = json.loads(raw)
    except json.JSONDecodeError as exc:
        report.fail(rel_registry, exc.lineno, f"invalid JSON: {exc.msg}")
        return

    features = data.get("features")
    if not isinstance(features, list):
        report.fail(rel_registry, 1, "top-level 'features' must be a JSON array")
        return

    seen_ids: set[str] = set()
    search_from = 0
    for feature in features:
        if not isinstance(feature, dict):
            report.fail(rel_registry, 1, "feature node must be a JSON object")
            continue
        fid = feature.get("id")
        id_needle = json.dumps(fid) if isinstance(fid, str) else None
        id_pos = raw.find(f'"id": {id_needle}', search_from) if id_needle else -1
        if id_pos < 0 and id_needle:
            id_pos = raw.find(id_needle, search_from)
        id_line = line_number_of(raw, raw[id_pos : id_pos + 1] or '"id"') if id_pos >= 0 else 1
        if not isinstance(fid, str) or not fid:
            report.fail(rel_registry, id_line, "feature is missing a string 'id'")
            continue
        if fid in seen_ids:
            report.fail(rel_registry, id_line, f"duplicate feature id: {fid}")
        seen_ids.add(fid)
        if id_pos >= 0:
            search_from = id_pos + 1
        report.features += 1

        files = feature.get("files", [])
        if not isinstance(files, list):
            report.fail(rel_registry, id_line, f"feature {fid}: 'files' must be an array")
            continue
        for entry in files:
            report.registry_file_refs += 1
            if not isinstance(entry, str):
                report.fail(rel_registry, id_line, f"feature {fid}: file entry must be a string")
                continue
            entry_needle = json.dumps(entry)
            entry_pos = raw.find(entry_needle, id_pos if id_pos >= 0 else 0)
            entry_line = line_number_of(raw, entry_needle, max(entry_pos, 0))
            if "*" in entry or "?" in entry:
                report.fail(
                    rel_registry,
                    entry_line,
                    f"glob wildcards are not allowed in feature file lists: {entry}",
                )
            parts = Path(entry).parts
            if entry.startswith(("/", "\\")) or ".." in parts:
                report.fail(
                    rel_registry,
                    entry_line,
                    f"invalid (absolute or traversal) registry path: {entry}",
                )
            elif not (root / entry).is_file():
                report.fail(
                    rel_registry,
                    entry_line,
                    f"listed file does not exist on disk: {entry}",
                )

        provenance = feature.get("provenance")
        if isinstance(provenance, dict):
            for key in ("tests", "artifacts"):
                for entry in provenance.get(key, []) or []:
                    if not isinstance(entry, str) or not PATH_LIKE_RE.search(entry):
                        continue
                    if "*" in entry or "?" in entry:
                        report.fail(
                            rel_registry,
                            id_line,
                            f"glob wildcards are not allowed in provenance.{key}: {entry}",
                        )
                    elif not (root / entry).is_file():
                        report.fail(
                            rel_registry,
                            id_line,
                            f"provenance.{key} path does not exist on disk: {entry}",
                        )


# ---------------------------------------------------------------------------
# Entry point
# ---------------------------------------------------------------------------

def collect_markdown_targets(root: Path) -> list[Path]:
    targets = [root / "README.md", root / "README.zh-CN.md"]
    targets.extend(sorted((root / "docs").rglob("*.md")))
    targets.extend(sorted((root / "deploy").rglob("*.md")))
    return [path for path in targets if path.is_file()]


def run(root: Path) -> Report:
    report = Report(root)
    slug_cache: dict[Path, set[str]] = {}
    for md_path in collect_markdown_targets(root):
        check_markdown_file(md_path, root, report, slug_cache)
    check_readme_parity(root, report)
    check_checksums(root, report)
    check_registry(root, report)
    return report


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Check Spawn docs links, anchors, README parity, checksums and registry."
    )
    parser.add_argument(
        "--root",
        default=None,
        help="repository root to check (default: inferred from this script's location)",
    )
    args = parser.parse_args(argv)

    if args.root:
        root = Path(args.root).resolve()
    else:
        root = Path(__file__).resolve().parent.parent
    if not root.is_dir() or not (root / "README.md").is_file():
        print(f"check-docs: not a repository root (no README.md): {root}", file=sys.stderr)
        return 2

    report = run(root)
    for finding in report.errors:
        print(finding)
    if report.errors:
        print(
            f"check-docs: FAIL — {len(report.errors)} finding(s) "
            f"across {report.md_files} markdown file(s)",
            file=sys.stderr,
        )
        return 1
    print(
        "check-docs: OK — "
        f"{report.md_files} markdown files, {report.links_checked} links "
        f"({report.anchors_checked} anchors), {report.checksums_verified} checksum entries, "
        f"{report.features} registry features / {report.registry_file_refs} file refs"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

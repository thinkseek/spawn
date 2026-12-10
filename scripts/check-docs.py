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
   ~~~, including fences indented inside list items), inline code spans and
   URI schemes (``http:``, ``https:``, ``mailto:``, ``t3-thread:``, ...) are
   ignored. Broken paths are reported as ``file:line: target``. A file that
   ends with an unclosed code fence is itself a finding.
2. Internal ``#anchor`` links against GitHub-compatible anchor ids. The
   heading slugger mirrors GitHub's GFM slugger: lower-case, keep Unicode
   letters/numbers/marks (so CJK headings slug to themselves) plus ``-``/
   ``_``/whitespace, drop every other punctuation character, and map EACH
   surviving whitespace character to one ``-`` WITHOUT collapsing runs
   (``Safety & Recovery`` -> strip ``&`` -> ``safety  recovery`` ->
   ``safety--recovery``). Duplicate headings get GitHub's ``-1``/``-2``
   suffixes. Real GitHub-supported raw HTML anchors ``<a id="...">`` and
   ``<a name="...">`` are also accepted. Pandoc-style ``{#id}`` heading
   attributes are NOT accepted: github.com does not render them as ids.
3. Heading-structure parity between ``README.md`` and
   ``README.zh-CN.md``: identical heading count and level sequence
   (the contract established by PR #412).
4. Every ``sha256sum``-style ``<64-hex>  <path>`` line embedded in
   ``deploy/systemd/README.md`` is verified against the repository-root
   relative paths the fence actually uses. The section must contain at least
   one such entry; an empty or indentation-hidden checksum section fails
   closed instead of passing with ``0 entries``.
5. Checksums referenced from ``web/THIRD_PARTY_NOTICES.md``: inline
   ``sha256sum`` lines (paths relative to ``web/``) and every referenced
   ``*.sha256`` manifest (entries resolved relative to that manifest's
   directory, as ``sha256sum -c`` does). The notice must reference at least
   one ``*.sha256`` manifest and every referenced manifest must contain at
   least one entry; otherwise the gate fails closed.
6. ``crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256`` against its
   fixture files; the manifest must contain at least one entry.
7. Fast structural validation of ``docs/feature-map/registry.json``:
   valid JSON, unique feature IDs, no ``*``/``?`` globs in file lists,
   no absolute/``..`` paths, and every listed file (and provenance
   test/artifact path) exists on disk. A declared top-level ``intent``
   array is checked as the exact mirror of
   ``spawn_core::feature_coverage::intent_problems``: clause ids and
   statements must be non-empty and unique, every non-root feature must
   name at least one declared clause in ``derives_from``, every named
   clause must exist, and every declared clause must be derived by at
   least one feature. Without an ``intent`` array, no feature may set
   ``derives_from``.
8. Fail-closed wild-file audit against the registry's own
   ``boundary.exclusions`` glob rules (a Python port of the
   ``feature_coverage.rs`` spawn-boundary matcher: ``*``/``?`` within a
   path segment, ``**`` for zero or more segments, and a trailing
   ``/**`` that also matches the directory itself). Every non-excluded
   file on disk must be registered to at least one feature; symlinked
   directories are never crawled and only in-root file symlinks count,
   exactly as the Rust inventory does. A registry without a ``boundary``
   key is audited with an empty exclusion list.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import subprocess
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
# manifest entries. Indenting a hash line therefore hides it from the count,
# which the minimum-entry fail-closed checks turn into a failure.
SHA_LINE_RE = re.compile(
    r"^(?P<hash>[0-9a-fA-F]{64})[ \t]+(?P<binary>\*?)(?P<path>[^ \t*].*?)[ \t]*$"
)
# Fenced code block marker. Leading spaces/tabs are accepted so fences nested
# inside list items (indented to the list content column, e.g. four/five
# spaces in docs/d6-cas-v1.md:165 or deploy/systemd/README.md:836+) are
# tracked. The marker character (` or ~) and its length are paired by the
# scanner; a closing fence must use the same character and at least the
# opening length with no info string.
FENCE_RE = re.compile(r"^(?P<lead>[ \t]*)(?P<marker>`{3,}|~{3,})(?P<info>.*)$")
ATX_HEADING_RE = re.compile(r"^(?P<hashes>#{1,6})[ \t]+(?P<text>.+?)[ \t]*#*[ \t]*$")
# Inline link: [label](destination). Images share the same shape and are
# checked too (their target is a relative asset path).
LINK_RE = re.compile(r"\[(?P<label>[^\]\n]*)\]\((?P<dest>[^)\n]+)\)")
INLINE_CODE_RE = re.compile(r"`+[^`\n]*?`+")
SCHEME_RE = re.compile(r"^[A-Za-z][A-Za-z0-9+.-]*:")
SHA_MANIFEST_REF_RE = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_./-]*\.sha256")
PATH_LIKE_RE = re.compile(r"[\\/]|\.[A-Za-z0-9]{1,8}$")
# Real GitHub-supported explicit anchors: raw HTML <a id="..."> /
# <a name="...">. Pandoc-style ``{#custom-id}`` heading attributes are
# intentionally not recognized: github.com's GFM renderer does not turn them
# into element ids (the braces/hash stay in the visible heading text and are
# slugged literally).
HTML_A_TAG_RE = re.compile(r"<a\b[^>]*>", re.IGNORECASE)
HTML_ANCHOR_ATTR_RE = re.compile(
    r"""\b(?P<attr>id|name)\s*=\s*(?:"(?P<dq>[^"]*)"|'(?P<sq>[^']*)'|(?P<uq>[^\s"'>]+))""",
    re.IGNORECASE,
)


def html_anchor_ids(line: str) -> list[str]:
    """Return every ``id``/``name`` value declared on ``<a>`` tags in ``line``."""
    ids: list[str] = []
    for tag in HTML_A_TAG_RE.finditer(line):
        for attr in HTML_ANCHOR_ATTR_RE.finditer(tag.group(0)):
            value = attr.group("dq")
            if value is None:
                value = attr.group("sq")
            if value is None:
                value = attr.group("uq")
            if value:
                ids.append(value)
    return ids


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
        self.wild_files = 0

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


def line_at_offset(text: str, offset: int) -> int:
    """1-based line number containing character offset ``offset``."""
    if offset < 0:
        return 1
    return text.count("\n", 0, offset) + 1


def read_text(path: Path) -> str:
    return path.read_text(encoding="utf-8")


# ---------------------------------------------------------------------------
# GitHub-compatible heading slugs (ASCII + CJK)
# ---------------------------------------------------------------------------

# Tag-like text INSIDE inline code (``<aa>`` placeholders, ``<->``) is not
# HTML: the Markdown renderer escapes it and the slug tail drops only the
# punctuation characters, keeping the inner words. Real raw HTML tags outside
# code are stripped so attribute/tag names never leak into the slug.
HEADING_HTML_TAG_RE = re.compile(r"<[^>]+>")
HEADING_CODE_RE = re.compile(r"`+([^`\n]*?)`+")


def visible_heading_text(text: str) -> str:
    """Lower-cased visible text of a heading before the char-class slug tail.

    Approximates the Markdown -> HTML -> textContent step of GitHub's anchor
    pipeline: inline code spans contribute their content verbatim (backticks
    are decoration); links/images contribute their visible label; real raw
    HTML tags outside code are stripped. The char-class tail in
    :func:`slugify_heading` matches the canonical ``github-slugger`` package
    on every heading in this repository (447/447 in the R-fix audit).
    """
    slug = text.strip().lower()
    # Links and images contribute their visible label (a label may itself
    # contain inline code, which the segment pass below unwraps).
    slug = re.sub(r"!\[([^\]]*)\]\([^)]*\)", r"\1", slug)
    slug = re.sub(r"\[([^\]]+)\]\([^)]*\)", r"\1", slug)

    pieces: list[str] = []
    pos = 0
    for match in HEADING_CODE_RE.finditer(slug):
        # Plain Markdown segment: strip real HTML tag syntax only.
        pieces.append(HEADING_HTML_TAG_RE.sub("", slug[pos : match.start()]))
        # Code segment: keep the content exactly (angle brackets etc. are
        # literal characters to the slugger's punctuation filter).
        pieces.append(match.group(1))
        pos = match.end()
    pieces.append(HEADING_HTML_TAG_RE.sub("", slug[pos:]))
    return "".join(pieces)


def slugify_heading(text: str, used: set[str]) -> str:
    """Return the GitHub anchor slug for a heading.

    Mirrors the GitHub GFM slugger behaviour used by github.com rendering:
    lower-case, drop inline Markdown decoration to its visible text, keep
    Unicode letters/numbers/combining marks plus ``-``/``_``/whitespace,
    drop every other punctuation character, and map EACH surviving
    whitespace character to a single hyphen WITHOUT collapsing consecutive
    whitespace (``Safety & Recovery`` -> ``safety  recovery`` after dropping
    ``&`` -> ``safety--recovery``). Leading/trailing whitespace left by
    dropped edge punctuation is trimmed first, matching the slugger's
    ``.trim()``. Duplicate slugs are suffixed ``-1``, ``-2``, ...
    CJK ideographs are Unicode letters and are therefore preserved.
    """
    slug = visible_heading_text(text)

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
    # One hyphen per whitespace character; runs are intentionally NOT collapsed.
    slug = re.sub(r"\s", "-", slug)

    base = slug
    suffix = 1
    while slug in used:
        slug = f"{base}-{suffix}"
        suffix += 1
    used.add(slug)
    return slug


def scan_markdown(
    text: str,
) -> tuple[list[tuple[int, int, str]], list[tuple[int, str]], int | None]:
    """Scan Markdown line structure outside fenced code blocks.

    Returns ``(headings, html_anchors, unclosed_fence_line)``:

    * ``headings`` is a list of ``(level, line_number, raw_text)`` for ATX
      headings;
    * ``html_anchors`` is a list of ``(line_number, anchor_id)`` for real
      ``<a id="...">`` / ``<a name="...">`` anchors;
    * ``unclosed_fence_line`` is the 1-based opening line of a fence still
      open at end of file, or ``None`` when every fence closes.
    """
    headings: list[tuple[int, int, str]] = []
    anchors: list[tuple[int, str]] = []
    in_fence = False
    fence_char = ""
    fence_len = 0
    fence_open_line = 0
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
                fence_open_line = lineno
                continue
            if ch == fence_char and length >= fence_len and not fence.group("info").strip():
                in_fence = False
                fence_char = ""
                fence_len = 0
                fence_open_line = 0
                continue
        if in_fence:
            continue
        for anchor_id in html_anchor_ids(raw_line):
            anchors.append((lineno, anchor_id))
        heading = ATX_HEADING_RE.match(raw_line)
        if heading:
            headings.append(
                (len(heading.group("hashes")), lineno, heading.group("text"))
            )
    unclosed_fence_line = fence_open_line if in_fence else None
    return headings, anchors, unclosed_fence_line


def parse_headings(text: str) -> list[tuple[int, int, str]]:
    """Return ``(level, line_number, raw_text)`` for ATX headings outside fences."""
    return scan_markdown(text)[0]


def heading_slug_set(text: str) -> set[str]:
    used: set[str] = set()
    slugs: set[str] = set()
    headings, anchors, _unclosed = scan_markdown(text)
    for _level, _line, heading_text in headings:
        slugs.add(slugify_heading(heading_text, used))
    # Real GitHub-supported raw HTML anchors are authoritative ids.
    for _line, anchor_id in anchors:
        slugs.add(anchor_id)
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

    _headings, _anchors, unclosed_fence_line = scan_markdown(text)
    if unclosed_fence_line is not None:
        report.fail(
            md_path,
            unclosed_fence_line,
            "unclosed code fence: this ```/~~~ fence has no matching closing fence "
            "before end of file (close every fenced block)",
        )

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
    #    At least one column-0 sha256sum entry must be present: an emptied
    #    or indentation-hidden section must fail rather than pass with 0.
    systemd_readme = root / "deploy" / "systemd" / "README.md"
    if systemd_readme.is_file():
        systemd_entries = verify_sha_lines(
            systemd_readme, read_text(systemd_readme), root, report
        )
        if systemd_entries < 1:
            report.fail(
                systemd_readme,
                1,
                "deploy/systemd/README.md must contain at least one sha256sum checksum "
                "entry (found 0 well-formed column-0 lines); an empty or indented "
                "checksum section is a fail-closed error",
            )
    else:
        report.fail("deploy/systemd/README.md", 1, "file missing")

    # 2) web/THIRD_PARTY_NOTICES.md: inline entries (web-relative) plus the
    #    *.sha256 manifests the notice points at (entries relative to the
    #    manifest directory, matching `sha256sum -c`). The notice must name
    #    at least one manifest and each manifest must have >= 1 entry.
    notices = root / "web" / "THIRD_PARTY_NOTICES.md"
    web_dir = root / "web"
    if notices.is_file():
        notices_text = read_text(notices)
        verify_sha_lines(notices, notices_text, web_dir, report)
        refs = sorted(set(SHA_MANIFEST_REF_RE.findall(notices_text)))
        if not refs:
            report.fail(
                notices,
                1,
                "web/THIRD_PARTY_NOTICES.md must reference at least one '*.sha256' "
                "checksum manifest (found 0); rewording/removing the manifest mention "
                "must not silently pass",
            )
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
            manifest_entries = verify_sha_lines(
                manifest, read_text(manifest), manifest.parent, report
            )
            if manifest_entries < 1:
                report.fail(
                    manifest,
                    1,
                    f"referenced checksum manifest {ref} contains zero sha256 entries; "
                    "a manifest with no entries is a fail-closed error",
                )
    else:
        report.fail("web/THIRD_PARTY_NOTICES.md", 1, "file missing")

    # 3) The spawn-ipc-v1 fixture manifest (bare file names, manifest dir).
    #    It must carry at least one entry.
    ipc_manifest = (
        root
        / "crates"
        / "spawn-core"
        / "testdata"
        / "spawn-ipc-v1"
        / "MANIFEST.sha256"
    )
    if ipc_manifest.is_file():
        ipc_entries = verify_sha_lines(
            ipc_manifest, read_text(ipc_manifest), ipc_manifest.parent, report
        )
        if ipc_entries < 1:
            report.fail(
                ipc_manifest,
                1,
                "crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256 must contain "
                "at least one sha256 entry (found 0); an emptied manifest is a fail-closed error",
            )
    else:
        report.fail(
            f"crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256",
            1,
            "file missing",
        )


# ---------------------------------------------------------------------------
# Registry structural validation
# ---------------------------------------------------------------------------

# Only these kinds may sit at the top of the map without a `derives_from`
# clause (mirrors `FeatureKind::may_be_root` in feature_coverage.rs).
ROOT_FEATURE_KINDS = frozenset({"domain", "initiative", "research-initiative"})


def _derives_from(feature: dict) -> list[str] | None:
    """A feature's `derives_from` ids, or None when it is not a string array."""
    raw = feature.get("derives_from", [])
    if raw is None:
        return []
    if not isinstance(raw, list) or any(not isinstance(entry, str) for entry in raw):
        return None
    return raw


def registry_intent_problems(data: dict) -> list[str]:
    """Python mirror of `spawn_core::feature_coverage::intent_problems`.

    Rule ① root-intent continuity: with no declared `intent`, only stray
    `derives_from` is reported; otherwise clauses must be non-empty and
    unique, every `derives_from` id declared, every non-root feature
    derived, and every clause covered by at least one feature.
    """
    features = data.get("features")
    features = [feature for feature in features if isinstance(feature, dict)] \
        if isinstance(features, list) else []
    raw_intent = data.get("intent")
    if raw_intent is not None and not isinstance(raw_intent, list):
        return ["registry 'intent' must be a JSON array"]
    clauses = raw_intent or []
    named: dict[str, list[str]] = {}
    malformed: list[str] = []
    for feature in features:
        derives = _derives_from(feature)
        if derives is None:
            malformed.append(
                f"feature `{feature.get('id')}`: 'derives_from' must be an array of strings"
            )
        elif derives:
            named[str(feature.get("id"))] = derives
    if not clauses:
        return malformed + [
            f"feature `{fid}` sets `derives_from` but registry declares no `intent`"
            for fid in named
        ]

    problems = list(malformed)
    declared: set[str] = set()
    for index, clause in enumerate(clauses):
        if not isinstance(clause, dict):
            problems.append(f"intent[{index}] must be a JSON object")
            continue
        cid = clause.get("id")
        statement = clause.get("statement")
        if not isinstance(cid, str) or not cid.strip() or not isinstance(statement, str) \
                or not statement.strip():
            problems.append(f"intent clause `{cid}` needs a non-empty id and statement")
        # The Rust pass inserts every string id, even one it just reported:
        # features deriving it are then "covered", not "undeclared".
        if isinstance(cid, str):
            if cid in declared:
                problems.append(f"intent clause `{cid}` is declared more than once")
            declared.add(cid)
    covered: set[str] = set()
    for feature in features:
        fid = str(feature.get("id"))
        derives = _derives_from(feature) or []
        if not derives and feature.get("kind") not in ROOT_FEATURE_KINDS:
            problems.append(f"feature `{fid}` is orphaned: no `derives_from` intent")
        for intent_id in derives:
            if intent_id in declared:
                covered.add(intent_id)
            else:
                problems.append(
                    f"feature `{fid}` derives from undeclared intent `{intent_id}`"
                )
    for intent_id in sorted(declared - covered):
        problems.append(f"intent clause `{intent_id}` is not derived by any feature")
    return problems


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

    resolved_root = root.resolve()
    tracked = _git_tracked_files(root, report)
    seen_ids: set[str] = set()
    search_from = 0
    for feature in features:
        if not isinstance(feature, dict):
            report.fail(rel_registry, 1, "feature node must be a JSON object")
            continue
        fid = feature.get("id")
        id_needle = json.dumps(fid) if isinstance(fid, str) else None
        # Locate this feature's own `"id"` key (the key+value pair first,
        # then the quoted value alone) at/after the previous feature. The
        # reported line is derived from the offset directly — never from a
        # one-character needle searched from the top of the file.
        id_pos = -1
        if id_needle:
            id_pos = raw.find(f'"id": {id_needle}', search_from)
            if id_pos < 0:
                id_pos = raw.find(f'"id":{id_needle}', search_from)
            if id_pos < 0:
                id_pos = raw.find(id_needle, search_from)
        id_line = line_at_offset(raw, id_pos) if id_pos >= 0 else 1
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
            entry_line = line_at_offset(raw, entry_pos) if entry_pos >= 0 else id_line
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
            elif not _is_valid_inventory_file(
                root / entry, resolved_root, Path(entry).as_posix(), tracked
            ):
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

    for problem in registry_intent_problems(data):
        report.fail(rel_registry, 1, problem)
    check_wild_files(root, data, report, tracked)


# ---------------------------------------------------------------------------
# Wild-file audit (stdlib Python port of feature_coverage.rs boundary rules)
# ---------------------------------------------------------------------------

def _segment_matches(pattern: str, text: str) -> bool:
    """Match one path segment with ``*`` (any run) and ``?`` (one char).

    Direct port of ``segment_matches`` in feature_coverage.rs, including
    its backtracking on a star.
    """
    pat = list(pattern)
    seg = list(text)
    pi = ti = 0
    star_idx: int | None = None
    match_idx = 0
    while ti < len(seg):
        if pi < len(pat) and (pat[pi] == "?" or pat[pi] == seg[ti]):
            pi += 1
            ti += 1
        elif pi < len(pat) and pat[pi] == "*":
            star_idx = pi
            match_idx = ti
            pi += 1
        elif star_idx is not None:
            pi = star_idx + 1
            match_idx += 1
            ti = match_idx
        else:
            return False
    while pi < len(pat) and pat[pi] == "*":
        pi += 1
    return pi == len(pat)


def _match_segments(pat: list[str], path: list[str]) -> bool:
    """Match segment lists where ``**`` means zero or more segments."""
    if not pat:
        return not path
    if pat[0] == "**":
        return _match_segments(pat[1:], path) or (
            bool(path) and _match_segments(pat, path[1:])
        )
    if not path:
        return False
    return _segment_matches(pat[0], path[0]) and _match_segments(pat[1:], path[1:])


def boundary_glob_matches(pattern: str, path: str) -> bool:
    """Mirror ``glob_matches`` in feature_coverage.rs exactly."""
    pattern = pattern.rstrip("/")
    path = path.rstrip("/")
    if pattern.endswith("/**"):
        prefix = pattern[:-3]
        if boundary_glob_matches(prefix, path):
            return True
    return _match_segments(pattern.split("/"), path.split("/"))


def _exclusion_patterns(data: dict) -> list[str]:
    """Read ``boundary.exclusions[*].pattern``; a missing boundary means
    no exclusions (fixture registries are allowed to omit the key)."""
    boundary = data.get("boundary")
    if not isinstance(boundary, dict):
        return []
    raw = boundary.get("exclusions", [])
    if not isinstance(raw, list):
        return []
    patterns: list[str] = []
    for rule in raw:
        if isinstance(rule, dict) and isinstance(rule.get("pattern"), str):
            patterns.append(rule["pattern"])
    return patterns


def _directory_is_excluded(patterns: list[str], dir_rel: str) -> bool:
    """Port of ``match_directory_exclusion``: only whole-subtree
    (``/**``) rules can prune a directory, and the rule matches the
    directory itself or a probe path below it."""
    probe = f"{dir_rel}/__probe__"
    for pattern in patterns:
        if pattern.endswith("/**") and (
            boundary_glob_matches(pattern, dir_rel)
            or boundary_glob_matches(pattern, probe)
        ):
            return True
    return False


def _file_is_excluded(patterns: list[str], rel: str) -> bool:
    return any(boundary_glob_matches(pattern, rel) for pattern in patterns)


def _is_within_root(root: Path, candidate: Path) -> bool:
    try:
        candidate.resolve().relative_to(root)
        return True
    except ValueError:
        return False


def _git_tracked_files(root: Path, report: Report) -> set[str]:
    """Return git-tracked POSIX relative paths under ``root``.

    Used solely to match ``feature_inventory.rs`` handling of dangling
    symlinks: a broken symlink counts only when tracked by git. Non-git
    scratch fixtures (without ``.git``) have no tracked dangling links; inside a
    git checkout or worktree, a failing ``git ls-files`` fails closed.
    """
    if not (root / ".git").exists():
        return set()
    try:
        proc = subprocess.run(
            ["git", "-C", str(root), "ls-files", "-z"],
            capture_output=True,
            check=False,
        )
    except OSError as err:
        report.fail(
            "docs/feature-map/registry.json",
            1,
            f"wild-file-walk: failed to query tracked files via git ls-files: {err}",
        )
        return set()
    if proc.returncode != 0:
        detail = proc.stderr.decode("utf-8", errors="replace").strip() or f"exit {proc.returncode}"
        report.fail(
            "docs/feature-map/registry.json",
            1,
            f"wild-file-walk: git ls-files failed: {detail}",
        )
        return set()
    return {
        entry.decode("utf-8", errors="surrogateescape")
        for entry in proc.stdout.split(b"\x00")
        if entry
    }


def _is_valid_inventory_file(
    full: Path, resolved_root: Path, rel: str, tracked: set[str]
) -> bool:
    """Return True iff ``full`` counts as a valid inventory/registry file.

    Matches ``feature_inventory.rs``: regular files pass; symlinks to regular
    files pass only when their target resolves within ``resolved_root``;
    symlinks to directories or special files are rejected; dangling symlinks
    pass only when tracked by git.
    """
    if os.path.islink(full):
        if os.path.isfile(full):
            return _is_within_root(resolved_root, full)
        if os.path.exists(full):
            return False
        return rel in tracked
    return os.path.isfile(full)


def _walk_in_scope_files(
    root: Path,
    patterns: list[str],
    tracked: set[str],
    walk_errors: list[str],
) -> set[str]:
    """Every non-excluded file below ``root`` as repo-relative POSIX paths.

    Symlinked directories are never crawled; files and symlinks follow
    ``_is_valid_inventory_file``, matching ``feature_inventory.rs``. Directory
    read errors are collected in ``walk_errors`` so callers fail closed.
    """
    resolved_root = root.resolve()
    in_scope: set[str] = set()

    def on_walk_error(err: OSError) -> None:
        location = err.filename or str(root)
        detail = err.strerror or str(err)
        walk_errors.append(f"wild-file-walk: cannot read {location}: {detail}")

    for dirpath, dirnames, filenames in os.walk(
        root, followlinks=False, onerror=on_walk_error
    ):
        rel_dir = Path(dirpath).relative_to(root).as_posix()
        if rel_dir == ".":
            rel_dir = ""
        kept_dirs = []
        for name in dirnames:
            full = os.path.join(dirpath, name)
            if os.path.islink(full):
                continue
            rel = f"{rel_dir}/{name}" if rel_dir else name
            if _directory_is_excluded(patterns, rel):
                continue
            kept_dirs.append(name)
        dirnames[:] = kept_dirs
        for name in filenames:
            full = os.path.join(dirpath, name)
            rel = f"{rel_dir}/{name}" if rel_dir else name
            if not _is_valid_inventory_file(Path(full), resolved_root, rel, tracked):
                continue
            if _file_is_excluded(patterns, rel):
                continue
            in_scope.add(rel)
    return in_scope


def check_wild_files(
    root: Path, data: dict, report: Report, tracked: set[str] | None = None
) -> None:
    """Fail closed on every in-scope disk file no feature registers."""
    patterns = _exclusion_patterns(data)
    registered: set[str] = set()
    features = data.get("features")
    if isinstance(features, list):
        for feature in features:
            if not isinstance(feature, dict):
                continue
            files = feature.get("files")
            if isinstance(files, list):
                registered.update(
                    entry for entry in files if isinstance(entry, str)
                )
    if tracked is None:
        tracked = _git_tracked_files(root, report)
    walk_errors: list[str] = []
    in_scope = _walk_in_scope_files(root, patterns, tracked, walk_errors)
    for err in walk_errors:
        report.fail("docs/feature-map/registry.json", 1, err)
    for rel in sorted(in_scope - registered):
        report.wild_files += 1
        report.fail(
            "docs/feature-map/registry.json",
            1,
            f"wild file not registered to any feature: {rel}",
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
        f"{report.features} registry features / {report.registry_file_refs} file refs, "
        f"{report.wild_files} wild files"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

#!/usr/bin/env python3
"""Documentation consistency gate for thinkseek/spawn (stdlib only)."""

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

SHA_LINE_RE = re.compile(
    r"^(?P<hash>[0-9a-fA-F]{64})[ \t]+(?P<binary>\*?)(?P<path>[^ \t*].*?)[ \t]*$"
)
HEX64_RE = re.compile(r"(?<![0-9a-fA-F])[0-9a-fA-F]{64}(?![0-9a-fA-F])")
CHECKSUM_IN_CODE_RE = re.compile(r"(?<![0-9a-fA-F])[0-9a-fA-F]{64}[ \t]+\*?\S")
FENCE_RE = re.compile(r"^(?P<lead> {0,3})(?P<marker>`{3,}|~{3,})(?P<info>.*)$")
MAX_EXCLUSION_SEGMENTS = 64
MAX_EXCLUSION_PATTERN_BYTES = 1024
ATX_HEADING_RE = re.compile(r"^(?P<hashes>#{1,6})[ \t]+(?P<text>.+?)[ \t]*#*[ \t]*$")
LINK_RE = re.compile(r"\[(?P<label>[^\]\n]*)\]\((?P<dest>[^)\n]+)\)")
INLINE_CODE_RE = re.compile(r"`+[^`\n]*?`+")
SCHEME_RE = re.compile(r"^[A-Za-z][A-Za-z0-9+.-]*:")
SHA_MANIFEST_REF_RE = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_./-]*\.sha256")
PATH_LIKE_RE = re.compile(r"[\\/]|\.[A-Za-z0-9]{1,8}$")
HTML_A_TAG_RE = re.compile(r"<a\b[^>]*>", re.IGNORECASE)
HTML_ANCHOR_ATTR_RE = re.compile(
    r"""\b(?P<attr>id|name)\s*=\s*(?:"(?P<dq>[^"]*)"|'(?P<sq>[^']*)'|(?P<uq>[^\s"'>]+))""",
    re.IGNORECASE,
)
HEADING_HTML_TAG_RE = re.compile(r"<[^>]+>")
HEADING_CODE_RE = re.compile(r"`+([^`\n]*?)`+")
ROOT_FEATURE_KINDS = frozenset({"domain", "initiative", "research-initiative"})
REL_REGISTRY = "docs/feature-map/registry.json"
REL_MANUAL = "docs/SPAWN-MANUAL.tree.md"
REL_AGENTS = "AGENTS.md"
MAX_AGENTS_BYTES = 4096
REL_API_DOC = "docs/api.md"
REL_NODE_PROTO_DOC = "docs/node-protocol-v1.md"
REL_SERVE_RS = "crates/spawn-cli/src/serve.rs"
REL_BRIDGE_RS = "crates/spawn-node-proto/src/terminal_bridge.rs"
TREE_BULLET_RE = re.compile(r"[├└]──\s+")
BACKTICK_TOK_RE = re.compile(r"`([^`\s]+)`")
SERVE_ROUTE_RE = re.compile(r'\(\s*"(GET|POST)"\s*,\s*"(/api/[^"]+)"\s*\)')
SERDE_RENAME_RE = re.compile(r'#\[\s*serde\s*\([^)]*\brename\s*=\s*"([^"]+)"')
NAV_VIEW_BLOCK_RE = re.compile(r"\bexport\s+type\s+NavView\s*=\s*(.*?);", re.S)
QUOTED_SLUG_RE = re.compile(r"""["']([a-z][a-z0-9-]*)["']""")
APP_VIEW_EQ_RE = re.compile(r"""\bview\s*===\s*["']([a-z][a-z0-9-]*)["']""")


class Report:
    """Collects ``file:line: message`` findings and summary counters."""

    def __init__(self, root: Path) -> None:
        self.root = root
        self.errors: list[str] = []
        self.md_files = self.links_checked = self.anchors_checked = 0
        self.checksums_verified = self.features = self.registry_file_refs = self.wild_files = 0

    def rel(self, path: Path) -> str:
        try:
            return path.resolve().relative_to(self.root.resolve()).as_posix()
        except ValueError:
            return path.as_posix()

    def fail(self, path: Path | str, line: int, message: str) -> None:
        loc = path if isinstance(path, str) else self.rel(path)
        self.errors.append(f"{loc}:{line}: {message}")


def line_at_offset(text: str, offset: int) -> int:
    return 1 if offset < 0 else text.count("\n", 0, offset) + 1


def line_number_of(text: str, needle: str, start: int = 0) -> int:
    return line_at_offset(text, text.find(needle, start))


def read_text(path: Path) -> str:
    return path.read_text(encoding="utf-8")


def html_anchor_ids(line: str) -> list[str]:
    ids: list[str] = []
    for tag in HTML_A_TAG_RE.finditer(line):
        for attr in HTML_ANCHOR_ATTR_RE.finditer(tag.group(0)):
            val = attr.group("dq")
            if val is None:
                val = attr.group("sq")
            if val is None:
                val = attr.group("uq")
            if val:
                ids.append(val)
    return ids


def visible_heading_text(text: str) -> str:
    slug = text.strip().lower()
    slug = re.sub(r"!\[([^\]]*)\]\([^)]*\)", r"\1", slug)
    slug = re.sub(r"\[([^\]]+)\]\([^)]*\)", r"\1", slug)
    pieces: list[str] = []
    pos = 0
    for match in HEADING_CODE_RE.finditer(slug):
        pieces.append(HEADING_HTML_TAG_RE.sub("", slug[pos : match.start()]))
        pieces.append(match.group(1))
        pos = match.end()
    pieces.append(HEADING_HTML_TAG_RE.sub("", slug[pos:]))
    return "".join(pieces)


def slugify_heading(text: str, used: set[str]) -> str:
    """GitHub GFM slugger: preserve Unicode letters/numbers/marks, map each space to '-'."""
    kept = [
        ch
        for ch in visible_heading_text(text)
        if ch in ("-", "_") or ch.isspace() or unicodedata.category(ch)[0] in ("L", "N", "M")
    ]
    base = re.sub(r"\s", "-", "".join(kept).strip())
    slug, suffix = base, 1
    while slug in used:
        slug = f"{base}-{suffix}"
        suffix += 1
    used.add(slug)
    return slug


def _match_fence_line(raw_line: str) -> tuple[str, int, str] | None:
    """Parse a CommonMark code-fence line into ``(marker_char, length, info)``."""
    fence = FENCE_RE.match(raw_line)
    if not fence:
        return None
    marker, info = fence.group("marker"), fence.group("info")
    ch, length = marker[0], len(marker)
    if ch == "`" and "`" in info:
        return None  # CommonMark: backtick fence info strings cannot contain backticks
    return ch, length, info


def scan_fence_states(
    lines: list[tuple[int, str]],
) -> tuple[list[tuple[int, str, str]], int | None]:
    """Single CommonMark fence state machine shared by Markdown scanning and checksum verification.

    Opening fences are 3+ backticks/tildes with an optional info string; a
    closing fence must use the opening marker char, be at least as long, and
    carry an empty info string. Returns ``(events, unclosed_open_line)`` where
    each event is ``(lineno, raw_line, kind)`` and kind is open/close/body/text.
    """
    events: list[tuple[int, str, str]] = []
    fence_char, fence_len, open_line = "", 0, None
    for lineno, raw_line in lines:
        fence = _match_fence_line(raw_line)
        if open_line is None:
            if fence is not None:
                fence_char, fence_len, open_line = fence[0], fence[1], lineno
                events.append((lineno, raw_line, "open"))
            else:
                events.append((lineno, raw_line, "text"))
        elif fence is not None and fence[0] == fence_char and fence[1] >= fence_len and not fence[2].strip():
            events.append((lineno, raw_line, "close"))
            fence_char, fence_len, open_line = "", 0, None
        else:
            events.append((lineno, raw_line, "body"))
    return events, open_line


def scan_markdown(
    text: str,
) -> tuple[
    list[tuple[int, int, str]],
    list[tuple[int, str]],
    int | None,
    list[tuple[int, str]],
]:
    """Scan unfenced Markdown lines, headings, HTML anchors, and unclosed fence line."""
    headings: list[tuple[int, int, str]] = []
    anchors: list[tuple[int, str]] = []
    unfenced: list[tuple[int, str]] = []
    lines = list(enumerate(text.splitlines(), start=1))
    events, unclosed = scan_fence_states(lines)
    for lineno, raw_line, kind in events:
        if kind != "text":
            continue
        unfenced.append((lineno, raw_line))
        for anchor_id in html_anchor_ids(raw_line):
            anchors.append((lineno, anchor_id))
        heading = ATX_HEADING_RE.match(raw_line)
        if heading:
            headings.append((len(heading.group("hashes")), lineno, heading.group("text")))
    return headings, anchors, unclosed, unfenced


def heading_slug_set(text: str) -> set[str]:
    used: set[str] = set()
    headings, anchors, _unclosed, _lines = scan_markdown(text)
    slugs = {slugify_heading(heading_text, used) for _lvl, _ln, heading_text in headings}
    slugs.update(anchor_id for _ln, anchor_id in anchors)
    return slugs


def split_destination(raw_dest: str) -> str:
    dest = raw_dest.strip()
    if dest.startswith("<"):
        end = dest.find(">")
        if end != -1:
            dest = dest[1:end] + dest[end + 1 :]
    tokens = dest.split()
    if tokens:
        dest = tokens[0]
    if len(dest) >= 2 and dest[0] == dest[-1] and dest[0] in ("'", '"'):
        dest = dest[1:-1]
    return dest


def check_markdown_file(
    md_path: Path, report: Report, slug_cache: dict[Path, set[str]]
) -> None:
    text = read_text(md_path)
    report.md_files += 1
    _headings, _anchors, unclosed_fence_line, unfenced = scan_markdown(text)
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

    def check_anchor(lineno: int, dest: str, target: Path, fragment: str) -> None:
        report.anchors_checked += 1
        wanted = unquote(fragment)
        if target.is_file() and target.suffix.lower() == ".md":
            if wanted not in slugs_for(target):
                report.fail(
                    md_path,
                    lineno,
                    f"broken anchor {dest!r}: no heading slug {wanted!r} in {report.rel(target)}",
                )

    for lineno, raw_line in unfenced:
        masked = INLINE_CODE_RE.sub(lambda m: " " * len(m.group(0)), raw_line)
        for match in LINK_RE.finditer(masked):
            dest = split_destination(match.group("dest"))
            if not dest or SCHEME_RE.match(dest):
                continue
            path_part, has_fragment, fragment = dest.partition("#")
            if not has_fragment:
                fragment = ""
            report.links_checked += 1
            if path_part == "":
                check_anchor(lineno, dest, md_path, fragment)
                continue
            target = (md_path.parent / unquote(path_part)).resolve()
            if not target.exists():
                report.fail(
                    md_path, lineno, f"broken relative link target: {dest} (resolved {target})"
                )
            elif fragment:
                check_anchor(lineno, dest, target, fragment)


def check_readme_parity(root: Path, report: Report) -> None:
    en, zh = root / "README.md", root / "README.zh-CN.md"
    if not en.is_file() or not zh.is_file():
        report.fail("README.md", 1, "README.md or README.zh-CN.md is missing")
        return
    en_heads = scan_markdown(read_text(en))[0]
    zh_heads = scan_markdown(read_text(zh))[0]
    en_levels = [lvl for lvl, _ln, _txt in en_heads]
    zh_levels = [lvl for lvl, _ln, _txt in zh_heads]
    if en_levels == zh_levels:
        return
    first_bad = en_heads[-1][1] if en_heads else 1
    for idx in range(max(len(en_heads), len(zh_heads))):
        e_lvl = en_heads[idx][0] if idx < len(en_heads) else None
        z_lvl = zh_heads[idx][0] if idx < len(zh_heads) else None
        if e_lvl != z_lvl:
            first_bad = en_heads[idx][1] if idx < len(en_heads) else zh_heads[idx][1]
            break
    report.fail(
        en,
        first_bad,
        "heading structure mismatch with README.zh-CN.md "
        f"(same count and level sequence required): EN {en_levels} ({len(en_heads)} headings) "
        f"vs ZH {zh_levels} ({len(zh_heads)} headings)",
    )


def verify_sha_lines(
    manifest: Path, text: str, base_dir: Path, report: Report, reject_unfenced: bool = False
) -> int:
    matched = 0
    markdown = manifest.suffix.lower() == ".md"
    lines = list(enumerate(text.splitlines(), start=1))
    if markdown:
        events, _unclosed = scan_fence_states(lines)
        if reject_unfenced:
            for lineno, raw_line, kind in events:
                if kind == "body":
                    continue
                masked = INLINE_CODE_RE.sub(lambda m: " " * len(m.group(0)), raw_line)
                in_code_checksum = any(
                    CHECKSUM_IN_CODE_RE.search(m.group(0))
                    for m in INLINE_CODE_RE.finditer(raw_line)
                )
                if HEX64_RE.search(masked) or in_code_checksum:
                    report.fail(
                        manifest,
                        lineno,
                        "unfenced sha256 checksum line (checksums must remain inside a fenced "
                        f"code block): {raw_line.strip()[:80]}",
                    )
        blocks, current = [], []
        for lineno, raw_line, kind in events:
            if kind == "body":
                current.append((lineno, raw_line))
            elif current:
                blocks.append(current)
                current = []
        if current:
            blocks.append(current)
    else:
        blocks = [lines]
    for block in blocks:
        if markdown and not any(
            SHA_LINE_RE.match(raw) or re.match(r"\s*[0-9a-fA-F]{16,}\b", raw)
            for _, raw in block
        ):
            continue
        for lineno, raw_line in block:
            match = SHA_LINE_RE.match(raw_line)
            if match:
                expected = match.group("hash").lower()
                rel = match.group("path").strip()
                matched += 1
                rel_parts = rel.replace("\\", "/").split("/")
                if rel.startswith(("/", "\\")) or ".." in rel_parts or re.match(r"^[A-Za-z]:", rel):
                    report.fail(
                        manifest,
                        lineno,
                        f"unsafe checksum path (absolute or parent traversal): {rel}",
                    )
                    continue
                target = base_dir / rel
                if not target.is_file():
                    report.fail(
                        manifest, lineno, f"checksum target missing: {rel} (expected sha256 {expected[:12]}...)"
                    )
                    continue
                actual = hashlib.sha256(target.read_bytes()).hexdigest()
                report.checksums_verified += 1
                if actual != expected:
                    report.fail(
                        manifest, lineno, f"sha256 mismatch for {rel}: embedded {expected} but file is {actual}"
                    )
            elif raw_line.strip() and not raw_line.lstrip().startswith("#"):
                report.fail(
                    manifest,
                    lineno,
                    f"malformed checksum line (expected '<64-hex>  <path>'): {raw_line.strip()[:80]}",
                )
    return matched


def check_checksums(root: Path, report: Report) -> None:
    def check_required(
        rel_path: str, base_dir: Path, empty_msg: str, reject_unfenced: bool = False
    ) -> str | None:
        path = root / rel_path
        if not path.is_file():
            report.fail(rel_path, 1, "file missing")
            return None
        text = read_text(path)
        if verify_sha_lines(path, text, base_dir, report, reject_unfenced=reject_unfenced) < 1 and empty_msg:
            report.fail(path, 1, empty_msg)
        return text

    check_required(
        "deploy/systemd/README.md",
        root,
        "deploy/systemd/README.md must contain at least one sha256sum checksum "
        "entry (found 0 well-formed column-0 lines); an empty or indented "
        "checksum section is a fail-closed error",
        reject_unfenced=True,
    )

    web_dir = root / "web"
    notices = web_dir / "THIRD_PARTY_NOTICES.md"
    notices_text = check_required("web/THIRD_PARTY_NOTICES.md", web_dir, "", reject_unfenced=True)
    if notices_text is not None:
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
                report.fail(
                    notices,
                    line_number_of(notices_text, ref),
                    f"referenced checksum manifest does not exist under web/: {ref}",
                )
                continue
            if verify_sha_lines(manifest, read_text(manifest), manifest.parent, report) < 1:
                report.fail(
                    manifest,
                    1,
                    f"referenced checksum manifest {ref} contains zero sha256 entries; "
                    "a manifest with no entries is a fail-closed error",
                )

    ipc_rel = "crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256"
    check_required(
        ipc_rel,
        (root / ipc_rel).parent,
        f"{ipc_rel} must contain at least one sha256 entry (found 0); "
        "an emptied manifest is a fail-closed error",
    )


def _derives_from(feature: dict) -> list[str] | None:
    raw = feature.get("derives_from", [])
    if raw is None:
        return []
    if not isinstance(raw, list) or any(not isinstance(e, str) for e in raw):
        return None
    return raw


def registry_intent_problems(data: dict) -> list[str]:
    """Mirror `spawn_core::feature_coverage::intent_problems`."""
    raw_features = data.get("features")
    features = [f for f in raw_features if isinstance(f, dict)] if isinstance(raw_features, list) else []
    raw_intent = data.get("intent")
    if raw_intent is not None and not isinstance(raw_intent, list):
        return ["registry 'intent' must be a JSON array"]
    clauses = raw_intent or []
    named: dict[str, list[str]] = {}
    problems: list[str] = []
    for feature in features:
        derives = _derives_from(feature)
        if derives is None:
            problems.append(
                f"feature `{feature.get('id')}`: 'derives_from' must be an array of strings"
            )
        elif derives:
            named[str(feature.get("id"))] = derives
    if not clauses:
        return problems + [
            f"feature `{fid}` sets `derives_from` but registry declares no `intent`" for fid in named
        ]

    declared: set[str] = set()
    for idx, clause in enumerate(clauses):
        if not isinstance(clause, dict):
            problems.append(f"intent[{idx}] must be a JSON object")
            continue
        cid, stmt = clause.get("id"), clause.get("statement")
        if not isinstance(cid, str) or not cid.strip() or not isinstance(stmt, str) or not stmt.strip():
            problems.append(f"intent clause `{cid}` needs a non-empty id and statement")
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
                problems.append(f"feature `{fid}` derives from undeclared intent `{intent_id}`")
    problems.extend(
        f"intent clause `{cid}` is not derived by any feature" for cid in sorted(declared - covered)
    )
    return problems


def _segment_matches(pattern: str, text: str) -> bool:
    pi = ti = match_idx = 0
    star_idx: int | None = None
    while ti < len(text):
        if pi < len(pattern) and (pattern[pi] == "?" or pattern[pi] == text[ti]):
            pi += 1
            ti += 1
        elif pi < len(pattern) and pattern[pi] == "*":
            star_idx, match_idx = pi, ti
            pi += 1
        elif star_idx is not None:
            match_idx += 1
            pi, ti = star_idx + 1, match_idx
        else:
            return False
    while pi < len(pattern) and pattern[pi] == "*":
        pi += 1
    return pi == len(pattern)


def _match_segments(pat: list[str], path: list[str]) -> bool:
    """Match whole path segments with ``**`` spanning zero or more (iterative DP, O(|pat|*|path|))."""
    m = len(path)
    dp = [False] * (m + 1)
    dp[0] = True
    for segment in pat:
        nxt = [False] * (m + 1)
        if segment == "**":
            nxt[0] = dp[0]
            for j in range(1, m + 1):
                nxt[j] = dp[j] or nxt[j - 1]
        else:
            for j in range(1, m + 1):
                nxt[j] = dp[j - 1] and _segment_matches(segment, path[j - 1])
        dp = nxt
    return dp[m]


def boundary_glob_matches(pattern: str, path: str) -> bool:
    pattern, path = pattern.rstrip("/"), path.rstrip("/")
    path_parts = path.split("/")
    candidate = pattern
    while True:
        if _match_segments(candidate.split("/"), path_parts):
            return True
        if not candidate.endswith("/**"):
            return False
        candidate = candidate[:-3].rstrip("/")


PROTECTED_EXCLUSION_ROOTS = ("crates", "web", "scripts", "docs")
PROTECTED_EXCLUSION_PROBES = {
    "crates": ("crates", "crates/__probe__", "crates/__probe__/src/lib.rs"),
    "web": ("web", "web/__probe__", "web/src/__probe__.tsx"),
    "scripts": ("scripts", "scripts/__probe__", "scripts/__probe__.sh"),
    "docs": ("docs", "docs/__probe__", "docs/__probe__.md"),
}
BROAD_EXCLUSION_PATTERNS = frozenset({
    "*", "**", "/**", "**/*", "**/**", "/*", "*/**", "*/*", "**/", "**/*.*",
})


def _exclusion_pattern_problem(pattern: str) -> str | None:
    p = pattern.strip()
    if not p:
        return "invalid boundary.exclusions entry: empty pattern"
    if len(p.encode("utf-8")) > MAX_EXCLUSION_PATTERN_BYTES:
        return (
            f"boundary.exclusions pattern {p[:64]!r}... exceeds the "
            f"{MAX_EXCLUSION_PATTERN_BYTES}-byte limit"
        )
    segments = [s for s in p.split("/") if s]
    if len(segments) > MAX_EXCLUSION_SEGMENTS:
        return (
            f"boundary.exclusions pattern {p[:64]!r}... has {len(segments)} segments "
            f"(max {MAX_EXCLUSION_SEGMENTS})"
        )
    if p in BROAD_EXCLUSION_PATTERNS or p.rstrip("/") in ("*", "**"):
        return (
            f"boundary.exclusions pattern {p!r} is overly broad "
            "(must not exclude the whole repository)"
        )
    if any(not seg for seg in p.split("/")):
        return f"boundary.exclusions pattern {p!r} contains an empty path segment"
    for root in PROTECTED_EXCLUSION_ROOTS:
        if any(boundary_glob_matches(p, probe) for probe in PROTECTED_EXCLUSION_PROBES[root]):
            return (
                f"boundary.exclusions pattern {p!r} blanket-excludes "
                f"source tree {root}/**"
            )
    return None


def _exclusion_patterns(data: dict) -> list[str]:
    boundary = data.get("boundary")
    raw = boundary.get("exclusions", []) if isinstance(boundary, dict) else []
    if not isinstance(raw, list):
        return []
    return [r["pattern"] for r in raw if isinstance(r, dict) and isinstance(r.get("pattern"), str)]


def validate_boundary_exclusions(data: dict) -> list[str]:
    """Reject malformed or overly broad boundary.exclusions entries."""
    problems: list[str] = []
    boundary = data.get("boundary")
    if boundary is None:
        return problems
    if not isinstance(boundary, dict):
        return ["boundary must be a JSON object"]
    raw = boundary.get("exclusions", [])
    if not isinstance(raw, list):
        return ["boundary.exclusions must be a JSON array"]
    for idx, item in enumerate(raw):
        if not isinstance(item, dict) or not isinstance(item.get("pattern"), str):
            problems.append(
                f"boundary.exclusions[{idx}] must be an object with a string pattern"
            )
            continue
        problem = _exclusion_pattern_problem(item["pattern"])
        if problem:
            problems.append(problem)
    return problems


def _directory_is_excluded(patterns: list[str], dir_rel: str) -> bool:
    probe = f"{dir_rel}/__probe__"
    return any(
        p.endswith("/**") and (boundary_glob_matches(p, dir_rel) or boundary_glob_matches(p, probe))
        for p in patterns
    )


def _is_within_root(resolved_root: Path, candidate: Path) -> bool:
    try:
        candidate.resolve().relative_to(resolved_root)
        return True
    except (ValueError, OSError, RuntimeError):
        return False


def _git_tracked_files(root: Path, report: Report) -> set[str]:
    if not (root / ".git").exists():
        return set()
    try:
        proc = subprocess.run(["git", "-C", str(root), "ls-files", "-z"], capture_output=True, check=False)
    except OSError as err:
        report.fail(REL_REGISTRY, 1, f"wild-file-walk: failed to query tracked files via git ls-files: {err}")
        return set()
    if proc.returncode != 0:
        detail = proc.stderr.decode("utf-8", errors="replace").strip() or f"exit {proc.returncode}"
        report.fail(REL_REGISTRY, 1, f"wild-file-walk: git ls-files failed: {detail}")
        return set()
    return {e.decode("utf-8", errors="surrogateescape") for e in proc.stdout.split(b"\x00") if e}


def _is_valid_inventory_file(full: Path, resolved_root: Path, rel: str, tracked: set[str]) -> bool:
    if os.path.islink(full):
        if not _is_within_root(resolved_root, full):
            return False
        if os.path.exists(full):
            return os.path.isfile(full) or os.path.isdir(full)
        return rel in tracked
    return os.path.isfile(full)


def check_wild_files(root: Path, data: dict, report: Report, tracked: set[str]) -> None:
    patterns = _exclusion_patterns(data)
    registered: set[str] = set()
    for feature in data.get("features") or []:
        if isinstance(feature, dict) and isinstance(feature.get("files"), list):
            registered.update(e for e in feature["files"] if isinstance(e, str))
    resolved_root = root.resolve()
    in_scope: set[str] = set()
    walk_errors: list[str] = []
    escaped: set[str] = set()

    def check_escape(rel: str, full: Path) -> bool:
        if not os.path.islink(full):
            return False
        if _is_within_root(resolved_root, full):
            return False
        if rel not in escaped:
            escaped.add(rel)
            report.fail(rel, 1, f"symlink resolves outside repository root: {rel}")
        return True

    # Every tracked symlink must resolve inside the repository root, even one
    # sitting under an excluded path that the walk prunes.
    for rel in sorted(tracked):
        full = root / rel
        if os.path.islink(full):
            check_escape(rel, full)

    def on_err(err: OSError) -> None:
        walk_errors.append(
            f"wild-file-walk: cannot read {err.filename or root}: {err.strerror or err}"
        )

    for dirpath, dirnames, filenames in os.walk(root, followlinks=False, onerror=on_err):
        rel_dir = Path(dirpath).relative_to(root).as_posix()
        rel_dir = "" if rel_dir == "." else rel_dir
        kept_dirs: list[str] = []
        for name in dirnames:
            full = Path(dirpath, name)
            rel = f"{rel_dir}/{name}" if rel_dir else name
            if os.path.islink(full):
                if check_escape(rel, full):
                    continue
                if not any(boundary_glob_matches(p, rel) for p in patterns) and _is_valid_inventory_file(
                    full, resolved_root, rel, tracked
                ):
                    in_scope.add(rel)
                continue
            if not _directory_is_excluded(patterns, rel):
                kept_dirs.append(name)
        dirnames[:] = kept_dirs
        for name in filenames:
            full = Path(dirpath, name)
            rel = f"{rel_dir}/{name}" if rel_dir else name
            if check_escape(rel, full):
                continue
            if _is_valid_inventory_file(full, resolved_root, rel, tracked) and not any(
                boundary_glob_matches(p, rel) for p in patterns
            ):
                in_scope.add(rel)

    for err in walk_errors:
        report.fail(REL_REGISTRY, 1, err)
    for rel in sorted(in_scope - registered):
        report.wild_files += 1
        report.fail(REL_REGISTRY, 1, f"wild file not registered to any feature: {rel}")


def check_registry(root: Path, report: Report) -> None:
    registry_path = root / REL_REGISTRY
    if not registry_path.is_file():
        report.fail(REL_REGISTRY, 1, "registry.json missing")
        return
    raw = read_text(registry_path)
    try:
        data = json.loads(raw)
    except json.JSONDecodeError as exc:
        report.fail(REL_REGISTRY, exc.lineno, f"invalid JSON: {exc.msg}")
        return
    features = data.get("features")
    if not isinstance(features, list):
        report.fail(REL_REGISTRY, 1, "top-level 'features' must be a JSON array")
        return
    for problem in validate_boundary_exclusions(data):
        report.fail(REL_REGISTRY, 1, problem)

    resolved_root = root.resolve()
    tracked = _git_tracked_files(root, report)
    seen_ids: set[str] = set()
    search_from = 0
    for feature in features:
        if not isinstance(feature, dict):
            report.fail(REL_REGISTRY, 1, "feature node must be a JSON object")
            continue
        fid = feature.get("id")
        id_pos = -1
        if isinstance(fid, str):
            needle = json.dumps(fid)
            for pat in (f'"id": {needle}', f'"id":{needle}', needle):
                id_pos = raw.find(pat, search_from)
                if id_pos >= 0:
                    break
        id_line = line_at_offset(raw, id_pos)
        if not isinstance(fid, str) or not fid:
            report.fail(REL_REGISTRY, id_line, "feature is missing a string 'id'")
            continue
        if fid in seen_ids:
            report.fail(REL_REGISTRY, id_line, f"duplicate feature id: {fid}")
        seen_ids.add(fid)
        if id_pos >= 0:
            search_from = id_pos + 1
        report.features += 1

        files = feature.get("files", [])
        if not isinstance(files, list):
            report.fail(REL_REGISTRY, id_line, f"feature {fid}: 'files' must be an array")
            continue
        for entry in files:
            report.registry_file_refs += 1
            if not isinstance(entry, str):
                report.fail(REL_REGISTRY, id_line, f"feature {fid}: file entry must be a string")
                continue
            entry_pos = raw.find(json.dumps(entry), max(0, id_pos))
            entry_line = line_at_offset(raw, entry_pos) if entry_pos >= 0 else id_line
            if "*" in entry or "?" in entry:
                report.fail(REL_REGISTRY, entry_line, f"glob wildcards are not allowed in feature file lists: {entry}")
            if entry.startswith(("/", "\\")) or ".." in Path(entry).parts:
                report.fail(REL_REGISTRY, entry_line, f"invalid (absolute or traversal) registry path: {entry}")
            elif not _is_valid_inventory_file(root / entry, resolved_root, Path(entry).as_posix(), tracked):
                report.fail(REL_REGISTRY, entry_line, f"listed file does not exist on disk: {entry}")

        prov = feature.get("provenance")
        if isinstance(prov, dict):
            for key in ("tests", "artifacts"):
                for entry in prov.get(key) or []:
                    if not isinstance(entry, str) or not PATH_LIKE_RE.search(entry):
                        continue
                    if "*" in entry or "?" in entry:
                        report.fail(REL_REGISTRY, id_line, f"glob wildcards are not allowed in provenance.{key}: {entry}")
                    elif not (root / entry).is_file():
                        report.fail(REL_REGISTRY, id_line, f"provenance.{key} path does not exist on disk: {entry}")

    for problem in registry_intent_problems(data):
        report.fail(REL_REGISTRY, 1, problem)
    check_wild_files(root, data, report, tracked)


def _extract_tree_list(text: str, marker: str) -> tuple[int, list[tuple[int, str]]]:
    """Extract backticked child entries under a tree node ``marker`` in SPAWN-MANUAL.tree.md."""
    lines = text.splitlines()
    for idx, line in enumerate(lines):
        if marker not in line:
            continue
        m_bullet = TREE_BULLET_RE.search(line)
        marker_col = m_bullet.start() if m_bullet else len(line) - len(line.lstrip())
        items: list[tuple[int, str]] = []
        for child_idx in range(idx + 1, len(lines)):
            child = lines[child_idx]
            stripped = child.strip()
            if not stripped or stripped == "│" or stripped.startswith("```"):
                break
            c_bullet = TREE_BULLET_RE.search(child)
            if c_bullet is None:
                break
            if c_bullet.start() <= marker_col:
                break
            tok = BACKTICK_TOK_RE.search(child, c_bullet.end())
            if tok:
                items.append((child_idx + 1, tok.group(1)))
        return idx + 1, items
    return 0, []


def _extract_braced_block(text: str, start_pos: int) -> str | None:
    open_brace = text.find("{", start_pos)
    if open_brace < 0:
        return None
    depth = 0
    for idx in range(open_brace, len(text)):
        ch = text[idx]
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return text[open_brace + 1 : idx]
    return None


def _file_links_to_manual(md_path: Path, manual_resolved: Path) -> bool:
    _h, _a, _u, unfenced = scan_markdown(read_text(md_path))
    for _ln, raw_line in unfenced:
        masked = INLINE_CODE_RE.sub(lambda m: " " * len(m.group(0)), raw_line)
        for match in LINK_RE.finditer(masked):
            dest = split_destination(match.group("dest"))
            if not dest or SCHEME_RE.match(dest):
                continue
            path_part = dest.partition("#")[0]
            if path_part and (md_path.parent / unquote(path_part)).resolve() == manual_resolved:
                return True
    return False


def check_manual_and_manifest(root: Path, report: Report) -> str | None:
    """Gates 1, 2, 4: SSOT entry links, strict docs/*.md manifest, and legacy tombstones."""
    manual_path, agents_path = root / REL_MANUAL, root / REL_AGENTS
    active = manual_path.is_file() or agents_path.is_file() or (root / "Cargo.toml").is_file()
    if not active:
        return None
    if not agents_path.is_file():
        report.fail(REL_AGENTS, 1, "AGENTS.md is missing (required coding-agent SSOT entrypoint)")
    else:
        agents_bytes = agents_path.stat().st_size
        if agents_bytes > MAX_AGENTS_BYTES:
            report.fail(
                REL_AGENTS,
                1,
                f"AGENTS.md is {agents_bytes} bytes, over the {MAX_AGENTS_BYTES}-byte hard limit",
            )
    if not manual_path.is_file():
        report.fail(REL_MANUAL, 1, f"{REL_MANUAL} is missing (required sole design SSOT)")
        return None

    manual_resolved = manual_path.resolve()
    for entry_rel in ("README.md", "README.zh-CN.md", REL_AGENTS):
        entry_path = root / entry_rel
        if entry_path.is_file() and not _file_links_to_manual(entry_path, manual_resolved):
            report.fail(entry_path, 1, f"{entry_rel} must link to {REL_MANUAL}")

    manual_text = read_text(manual_path)
    m_line, manifest_rows = _extract_tree_list(manual_text, "Allowed_Docs_Manifest")
    if not manifest_rows:
        report.fail(manual_path, m_line or 1, "Allowed_Docs_Manifest missing or empty")
    else:
        declared = {entry for _ln, entry in manifest_rows}
        actual = {p.relative_to(root).as_posix() for p in (root / "docs").rglob("*.md")}
        for extra in sorted(actual - declared):
            report.fail(extra, 1, f"unlisted docs/*.md file not declared in {REL_MANUAL} Allowed_Docs_Manifest")
        for ln, entry in manifest_rows:
            if entry not in actual:
                report.fail(manual_path, ln, f"Allowed_Docs_Manifest declares missing file: {entry}")

    t_line, tombstones = _extract_tree_list(manual_text, "Banned_Legacy_Files")
    if not tombstones:
        report.fail(manual_path, t_line or 1, "Banned_Legacy_Files missing or empty")
    else:
        for ln, rel in tombstones:
            candidate = root / rel
            if candidate.exists() or os.path.islink(candidate):
                report.fail(rel, 1, f"banned legacy tombstone file reappeared (declared at {REL_MANUAL}:{ln})")
    return manual_text


def check_web_route_parity(root: Path, manual_text: str | None, report: Report) -> None:
    """Gate 3: every canonical top-level web route in App.tsx / navigation.ts is in SPAWN-MANUAL."""
    if manual_text is None:
        return
    nav_path, app_path = root / "web/src/navigation.ts", root / "web/src/App.tsx"
    if not nav_path.is_file() and not app_path.is_file():
        return
    routes: set[str] = set()
    if nav_path.is_file():
        m = NAV_VIEW_BLOCK_RE.search(read_text(nav_path))
        if m:
            routes.update(QUOTED_SLUG_RE.findall(m.group(1)))
    if app_path.is_file():
        routes.update(APP_VIEW_EQ_RE.findall(read_text(app_path)))
    if not routes:
        src = nav_path if nav_path.is_file() else app_path
        report.fail(src, 1, "web route parity failed closed: parsed 0 top-level routes")
        return
    for slug in sorted(routes):
        if f"#/{slug}" not in manual_text:
            report.fail(REL_MANUAL, 1, f"missing canonical web route `#/{slug}` in {REL_MANUAL}")


def check_http_and_bridge_parity(root: Path, manual_text: str | None, report: Report) -> None:
    """Gate 5: serve.rs ROUTES <-> docs/api.md and BridgeRpcCommand <-> docs/node-protocol-v1.md."""
    serve_path = root / REL_SERVE_RS
    if serve_path.is_file():
        serve_text = read_text(serve_path)
        marker = serve_text.find("const ROUTES")
        end = serve_text.find("];", marker) if marker >= 0 else -1
        routes = SERVE_ROUTE_RE.findall(serve_text[marker:end]) if marker >= 0 and end > marker else []
        if not routes:
            report.fail(serve_path, 1, "HTTP route parity failed closed: parsed 0 routes from ROUTES")
        else:
            api_path = root / REL_API_DOC
            if not api_path.is_file():
                report.fail(REL_API_DOC, 1, f"{REL_API_DOC} is missing")
            else:
                api_text = read_text(api_path)
                for method, pattern in routes:
                    row_prefix = f"| {method} | `{pattern}` |"
                    if row_prefix not in api_text:
                        report.fail(api_path, 1, f"missing canonical HTTP route in {REL_API_DOC}: {method} {pattern}")

    bridge_path = root / REL_BRIDGE_RS
    if bridge_path.is_file():
        bridge_text = read_text(bridge_path)
        enum_pos = bridge_text.find("pub enum BridgeRpcCommand")
        body = _extract_braced_block(bridge_text, enum_pos) if enum_pos >= 0 else None
        methods = SERDE_RENAME_RE.findall(body) if body else []
        if not methods:
            report.fail(bridge_path, 1, "BridgeRpcCommand parity failed closed: parsed 0 serde rename methods")
        else:
            proto_path = root / REL_NODE_PROTO_DOC
            if not proto_path.is_file():
                report.fail(REL_NODE_PROTO_DOC, 1, f"{REL_NODE_PROTO_DOC} is missing")
            else:
                proto_text = read_text(proto_path)
                for method in methods:
                    if f"`{method}`" not in proto_text:
                        report.fail(
                            proto_path,
                            1,
                            f"missing BridgeRpcCommand method `{method}` in {REL_NODE_PROTO_DOC}",
                        )
            if manual_text is not None and "guardian.ensure" in methods and "`guardian.ensure`" not in manual_text:
                report.fail(REL_MANUAL, 1, f"missing `guardian.ensure` RPC in {REL_MANUAL}")


def run(root: Path) -> Report:
    report = Report(root)
    slug_cache: dict[Path, set[str]] = {}
    targets = [root / "README.md", root / "README.zh-CN.md", root / REL_AGENTS]
    targets.extend(sorted((root / "docs").rglob("*.md")))
    targets.extend(sorted((root / "deploy").rglob("*.md")))
    for md_path in (p for p in targets if p.is_file()):
        check_markdown_file(md_path, report, slug_cache)
    check_readme_parity(root, report)
    check_checksums(root, report)
    check_registry(root, report)
    manual_text = check_manual_and_manifest(root, report)
    check_web_route_parity(root, manual_text, report)
    check_http_and_bridge_parity(root, manual_text, report)
    return report


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Check Spawn docs links, anchors, README parity, checksums and registry."
    )
    parser.add_argument("--root", default=None, help="repository root to check")
    args = parser.parse_args(argv)
    root = Path(args.root).resolve() if args.root else Path(__file__).resolve().parent.parent
    if not root.is_dir() or not (root / "README.md").is_file():
        print(f"check-docs: not a repository root (no README.md): {root}", file=sys.stderr)
        return 2
    report = run(root)
    for finding in report.errors:
        print(finding)
    if report.errors:
        print(
            f"check-docs: FAIL — {len(report.errors)} finding(s) across {report.md_files} markdown file(s)",
            file=sys.stderr,
        )
        return 1
    print(
        f"check-docs: OK — {report.md_files} markdown files, {report.links_checked} links "
        f"({report.anchors_checked} anchors), {report.checksums_verified} checksum entries, "
        f"{report.features} registry features / {report.registry_file_refs} file refs, "
        f"{report.wild_files} wild files"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

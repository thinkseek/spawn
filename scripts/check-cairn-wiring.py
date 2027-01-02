#!/usr/bin/env python3
"""Cairn wiring, proof-hash, SQL ghost-constant, and sibling Go parity ratchet.

Enforces three empirical invariants surfaced by multi-agent audits:
1. Every `spec/cairn/*.ca` kernel matches its sealed `.proof.json` (`sources` + `rust_sha256`).
2. Every required function of every `spec/cairn/*.ca` kernel has >= 1 real non-test production
   Rust call site under `crates/` (after stripping comments, string literals, `#[cfg(test)]`,
   `mod` declarations, and `use` statements; prevents proved-but-unwired mirages).
3. Shared SQL boundary constants in `crates/spawn-postgres/sql/schema.sql` (and emitted Go
   artifacts when a sibling `../spawn-node` checkout exists) stay locked to the `.ca` SSOT.
"""

from __future__ import annotations

import hashlib
import json
import re
import shutil
import subprocess
import sys
from pathlib import Path
from typing import TypedDict

ROOT = Path(__file__).resolve().parent.parent


class KernelSpec(TypedDict, total=False):
    rust: str
    module: str
    required_fns: tuple[str, ...]
    go_sibling: str
    auto_discovered: bool


KERNELS: dict[str, KernelSpec] = {
    "agent_control_lease": {
        "rust": "crates/spawn-cli/src/serve/agent_lease_verified.rs",
        "module": "agent_lease_verified",
        "required_fns": (
            "spawn_agent_control_lease_decide_control_lease",
            "spawn_agent_control_lease_compute_expiry_ms",
        ),
    },
    "canary_routing": {
        "rust": "crates/spawn-cli/src/grading/canary_routing_verified.rs",
        "module": "canary_routing_verified",
        "required_fns": (
            "spawn_canary_routing_canary_context_allowed",
            "spawn_canary_routing_decide_canary_admissibility",
        ),
    },
    "cas_gc_fence": {
        "rust": "crates/spawn-cas/src/cas_gc_fence_verified.rs",
        "module": "cas_gc_fence_verified",
        "required_fns": (
            "spawn_cas_gc_fence_step_unreach",
            "spawn_cas_gc_fence_decide_gc_action",
        ),
    },
    "l0_budget": {
        "rust": "crates/spawn-core/src/l0_budget/cairn_verified.rs",
        "module": "cairn_verified",
        "required_fns": (
            "spawn_l0_budget_usable_tmpfs_mb",
            "spawn_l0_budget_grant_for_usable_mb",
            "spawn_l0_budget_floor_over_cap",
            "spawn_l0_budget_fitted_min_free_gb",
            "spawn_l0_budget_auto_gate_cap_mb",
            "spawn_l0_budget_adaptive_gate_grant_mb",
            "spawn_l0_budget_resolve_l0_budget",
        ),
        "go_sibling": "executor/l0_budget_verified.go",
    },
    "lease_fence": {
        "rust": "crates/spawn-core/src/node_proto/lease_fence_verified.rs",
        "module": "lease_fence_verified",
        "required_fns": (
            "spawn_lease_fence_validate_failover_policy",
        ),
        "go_sibling": "leases/lease_fence_verified.go",
    },
    "mission_halt_fence": {
        "rust": "crates/spawn-core/src/verified/mission_halt_fence.rs",
        "module": "mission_halt_fence",
        "required_fns": (
            "spawn_mission_halt_fence_settlement_strikes",
            "spawn_mission_halt_fence_halt_strike_increments",
            "spawn_mission_halt_fence_saturating_elapsed_ms",
            "spawn_mission_halt_fence_auto_resume_allowed",
        ),
    },
    "result_outcome": {
        "rust": "crates/spawn-core/src/node_proto/result_outcome_verified.rs",
        "module": "result_outcome_verified",
        "required_fns": (
            "spawn_result_outcome_classify_wire_outcome",
            "spawn_result_outcome_classify_wrapper_disposition",
            "spawn_result_outcome_is_post_run_handback_failure",
        ),
        "go_sibling": "result/result_outcome_verified.go",
    },
    "task_recovery_aimd": {
        "rust": "crates/spawn-core/src/task_recovery_verified.rs",
        "module": "task_recovery_verified",
        "required_fns": (
            "spawn_task_recovery_aimd_clamp_cooldown_ms",
            "spawn_task_recovery_aimd_aimd_cap_clamp",
            "spawn_task_recovery_aimd_aimd_step_on_success",
            "spawn_task_recovery_aimd_aimd_step_on_throttle",
            "spawn_task_recovery_aimd_should_trigger_reauth",
            "spawn_task_recovery_aimd_decide_auto_retry",
        ),
    },
    "tier_watermarks": {
        "rust": "crates/spawn-core/src/node_proto/tier_watermarks_verified.rs",
        "module": "tier_watermarks_verified",
        "required_fns": (
            "spawn_tier_watermarks_validate_beat_memory",
            "spawn_tier_watermarks_validate_scratch_budget",
        ),
        "go_sibling": "tiers/tier_watermarks_verified.go",
    },
}

CHAR_LITERAL_RE = re.compile(
    r"'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.)|[^'\\])'"
)
MOD_DECL_RE = re.compile(
    r"\b(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+[A-Za-z_][A-Za-z0-9_]*\s*;"
)
USE_DECL_RE = re.compile(
    r"\b(?:pub(?:\s*\([^)]*\))?\s+)?use\s+[^;]*;"
)


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def is_prod_rs(rel: Path, exclude: Path) -> bool:
    if rel == exclude or rel.suffix != ".rs":
        return False
    parts = rel.parts
    if "tests" in parts or "benches" in parts or "examples" in parts:
        return False
    name = rel.name
    if name == "tests.rs" or name.endswith("_tests.rs") or name.endswith("_test.rs"):
        return False
    return True


def strip_rust_comments_and_strings(src: str) -> str:
    out: list[str] = []
    i = 0
    n = len(src)
    while i < n:
        ch = src[i]
        nxt = src[i + 1] if i + 1 < n else ""
        if ch == "/" and nxt == "/":
            i += 2
            while i < n and src[i] != "\n":
                i += 1
            continue
        if ch == "/" and nxt == "*":
            depth = 1
            i += 2
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    if src[i] == "\n":
                        out.append("\n")
                    i += 1
            out.append(" ")
            continue
        prev = src[i - 1] if i > 0 else ""
        ident_prev = prev.isalnum() or prev == "_"
        if not ident_prev and (
            (ch == "r" and nxt in ('"', "#"))
            or (ch == "b" and nxt == "r" and i + 2 < n and src[i + 2] in ('"', "#"))
        ):
            j = i + (2 if ch == "b" else 1)
            hashes = 0
            while j < n and src[j] == "#":
                hashes += 1
                j += 1
            if j < n and src[j] == '"':
                close = '"' + ("#" * hashes)
                end = src.find(close, j + 1)
                if end >= 0:
                    out.append('""')
                    out.extend("\n" for c in src[j + 1 : end] if c == "\n")
                    i = end + len(close)
                    continue
        if ch == '"' or (not ident_prev and ch == "b" and nxt == '"'):
            i += 2 if ch == "b" else 1
            out.append('""')
            while i < n:
                c = src[i]
                if c == "\\":
                    if i + 1 < n and src[i + 1] == "\n":
                        out.append("\n")
                    i += 2
                    continue
                if c == "\n":
                    out.append("\n")
                i += 1
                if c == '"':
                    break
            continue
        if ch == "'" and (not ident_prev or prev == "b"):
            m = CHAR_LITERAL_RE.match(src, i)
            if m:
                out.append("''")
                i = m.end()
                continue
        out.append(ch)
        i += 1
    return "".join(out)


def strip_cfg_test(src: str) -> str:
    out: list[str] = []
    i = 0
    n = len(src)
    while i < n:
        idx = src.find("#[cfg(test)]", i)
        if idx < 0:
            out.append(src[i:])
            break
        out.append(src[i:idx])
        j = idx + len("#[cfg(test)]")
        while j < n:
            while j < n and src[j].isspace():
                j += 1
            if src.startswith("#[", j):
                depth = 0
                while j < n:
                    if src[j] == "[":
                        depth += 1
                    elif src[j] == "]":
                        depth -= 1
                        if depth == 0:
                            j += 1
                            break
                    j += 1
                continue
            break
        if src.startswith("use ", j) or src.startswith("pub use ", j) or src.startswith("pub(", j) and " use " in src[j : j + 24]:
            semi = src.find(";", j)
            i = n if semi < 0 else semi + 1
            continue
        while j < n and src[j] not in "{;":
            j += 1
        if j >= n:
            break
        if src[j] == ";":
            i = j + 1
            continue
        depth = 0
        while j < n:
            if src[j] == "{":
                depth += 1
            elif src[j] == "}":
                depth -= 1
                if depth == 0:
                    j += 1
                    break
            j += 1
        i = j
    return "".join(out)


USE_ALIAS_RE = re.compile(r"\b(spawn_[A-Za-z0-9_]+)\s+as\s+([A-Za-z_][A-Za-z0-9_]*)\b")


def strip_decls(src: str) -> str:
    return USE_DECL_RE.sub(" ", MOD_DECL_RE.sub(" ", src))


def prod_code_body_and_aliases(src: str) -> tuple[str, dict[str, set[str]]]:
    cleaned = strip_cfg_test(strip_rust_comments_and_strings(src))
    aliases: dict[str, set[str]] = {}
    for use_match in USE_DECL_RE.finditer(cleaned):
        for orig, alias in USE_ALIAS_RE.findall(use_match.group(0)):
            if alias != "_":
                aliases.setdefault(orig, set()).add(alias)
    return strip_decls(cleaned), aliases


def has_real_call(body: str, module: str, fn_name: str, aliases: dict[str, set[str]] | None = None) -> bool:
    names = [fn_name]
    if aliases and fn_name in aliases:
        names.extend(sorted(aliases[fn_name]))
    escaped_mod = re.escape(module)
    for name in names:
        escaped_fn = re.escape(name)
        pattern = re.compile(
            rf"(?<![A-Za-z0-9_.])(?:{escaped_mod}::(?={escaped_fn}\s*\()|(?<!:)){escaped_fn}\s*\("
        )
        for match in pattern.finditer(body):
            prefix = body[max(0, match.start() - 16) : match.start()].rstrip()
            if re.search(r"\bfn$", prefix):
                continue
            return True
    return False


def run_optional_cairnc_lint(ca_files: list[Path], errors: list[str]) -> str:
    cairnc = shutil.which("cairnc")
    if cairnc is None:
        print("check-cairn-wiring: SKIP: cairnc not found in PATH; skipping cairnc lint/proof check")
        return "skipped"

    manifest = ROOT / "cairn.manifest.json"
    if not manifest.is_file():
        errors.append("missing cairn.manifest.json at repo root")
        return f"0/{len(ca_files)}"
    try:
        proc = subprocess.run(
            [cairnc, "lint", "--manifest", str(manifest), "--require-total-rules", "--json"],
            capture_output=True,
            text=True,
            timeout=300,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        errors.append(f"cairnc lint --manifest: failed to execute cairnc: {exc}")
        return f"0/{len(ca_files)}"

    checked = 0
    try:
        payload = json.loads(proc.stdout)
    except json.JSONDecodeError:
        detail = (proc.stderr or proc.stdout).strip() or f"exit {proc.returncode}"
        errors.append(f"cairnc lint --manifest: invalid JSON output ({detail})")
        payload = None
    if isinstance(payload, dict):
        warnings = payload.get("warnings")
        if isinstance(warnings, list) and warnings:
            for warn in warnings:
                if isinstance(warn, dict):
                    code = warn.get("code", "unknown")
                    op = warn.get("op", "?")
                    msg = warn.get("message", "")
                    errors.append(f"cairnc lint --manifest: {code} in {op}: {msg}")
                else:
                    errors.append(f"cairnc lint --manifest: {warn}")
        elif proc.returncode != 0 or payload.get("ok") is not True or not isinstance(warnings, list):
            detail = (proc.stderr or proc.stdout).strip() or f"exit {proc.returncode}"
            errors.append(f"cairnc lint --manifest: lint failed ({detail})")
        else:
            checked = len(ca_files)

    try:
        pv = subprocess.run(
            [cairnc, "proof", "verify", "--manifest", str(manifest), "--json"],
            capture_output=True,
            text=True,
            timeout=300,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        errors.append(f"cairnc proof verify --manifest: failed to execute cairnc: {exc}")
    else:
        try:
            proof_payload = json.loads(pv.stdout)
        except json.JSONDecodeError:
            detail = (pv.stderr or pv.stdout).strip() or f"exit {pv.returncode}"
            errors.append(f"cairnc proof verify --manifest: invalid JSON output ({detail})")
        else:
            if pv.returncode != 0 or proof_payload.get("ok") is not True:
                detail = proof_payload.get("message") or (pv.stderr or pv.stdout).strip() or f"exit {pv.returncode}"
                errors.append(f"cairnc proof verify --manifest failed: {detail}")
    return f"{checked}/{len(ca_files)}"


PUB_SPAWN_FN_RE = re.compile(r"\bpub\s+(?:const\s+)?fn\s+(spawn_[A-Za-z0-9_]+)\s*\(")


def discover_kernel(
    stem: str,
    cairn_dir: Path,
    prod_rs_files: list[Path],
    rs_hashes: dict[Path, str],
    errors: list[str],
) -> KernelSpec | None:
    proof_path = cairn_dir / f"{stem}.proof.json"
    if not proof_path.is_file():
        errors.append(f"missing required Cairn artifact: {proof_path.relative_to(ROOT)}")
        return None
    try:
        proof = json.loads(proof_path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        errors.append(f"{stem}: invalid JSON in {proof_path.name}: {exc}")
        return None
    want_rust = proof.get("rust_sha256")
    if not isinstance(want_rust, str) or re.fullmatch(r"[0-9a-f]{64}", want_rust) is None:
        errors.append(f"{stem}: {proof_path.name} missing 64-hex rust_sha256 for auto-discovery")
        return None
    matches = [rel for rel in prod_rs_files if rs_hashes.get(rel) == want_rust]
    if not matches:
        errors.append(
            f"{stem}: no crates/**/*.rs file matches {proof_path.name} rust_sha256 {want_rust[:12]}"
        )
        return None
    rust_rel = sorted(matches)[0]
    raw = (ROOT / rust_rel).read_text(encoding="utf-8", errors="ignore")
    fns = tuple(dict.fromkeys(PUB_SPAWN_FN_RE.findall(strip_rust_comments_and_strings(raw))))
    if not fns:
        errors.append(f"{stem}: discovered {rust_rel} exports no `pub fn spawn_*` functions")
        return None
    return {
        "rust": str(rust_rel),
        "module": rust_rel.stem,
        "required_fns": fns,
        "auto_discovered": True,
    }


def main() -> int:
    errors: list[str] = []
    cairn_dir = ROOT / "spec" / "cairn"
    on_disk = sorted(p.stem for p in cairn_dir.glob("*.ca"))
    prod_rs_files = [
        p.relative_to(ROOT)
        for p in (ROOT / "crates").rglob("*.rs")
    ]
    active_kernels: dict[str, KernelSpec] = dict(KERNELS)
    unregistered = [stem for stem in on_disk if stem not in active_kernels]
    if unregistered:
        rs_hashes = {rel: sha256_file(ROOT / rel) for rel in prod_rs_files}
        for stem in unregistered:
            spec = discover_kernel(stem, cairn_dir, prod_rs_files, rs_hashes, errors)
            if spec is not None:
                active_kernels[stem] = spec

    all_required_fns = tuple(
        fn_name for meta in active_kernels.values() for fn_name in meta["required_fns"]
    )
    prod_bodies: dict[Path, tuple[str, dict[str, set[str]]]] = {}
    for rel in prod_rs_files:
        if not is_prod_rs(rel, Path("__none__")):
            continue
        raw = (ROOT / rel).read_text(encoding="utf-8", errors="ignore")
        if any(fn_name in raw for fn_name in all_required_fns):
            prod_bodies[rel] = prod_code_body_and_aliases(raw)

    sibling_node = ROOT.parent / "spawn-node"
    has_sibling_node = sibling_node.is_dir()
    if not has_sibling_node:
        print(f"check-cairn-wiring: SKIP: sibling repo ../spawn-node not found at {sibling_node}; skipping Go parity check")
    go_checked = 0

    for stem, meta in sorted(active_kernels.items()):
        ca_path = cairn_dir / f"{stem}.ca"
        proof_path = cairn_dir / f"{stem}.proof.json"
        rust_rel = Path(meta["rust"])
        rust_path = ROOT / rust_rel
        for p in (ca_path, proof_path, rust_path):
            if not p.is_file():
                errors.append(f"missing required Cairn artifact: {p.relative_to(ROOT)}")
                continue
        if not (ca_path.is_file() and proof_path.is_file() and rust_path.is_file()):
            continue

        proof = json.loads(proof_path.read_text(encoding="utf-8"))
        ca_hash = sha256_file(ca_path)
        src_hashes = {s.get("sha256") for s in proof.get("sources", []) if isinstance(s, dict)}
        if ca_hash not in src_hashes:
            errors.append(f"{stem}: spec/cairn/{stem}.ca sha256 {ca_hash[:12]} drifted from {proof_path.name}")

        rust_hash = sha256_file(rust_path)
        want_rust = proof.get("rust_sha256")
        if want_rust != rust_hash:
            errors.append(f"{stem}: {rust_rel} sha256 {rust_hash[:12]} != proof rust_sha256 {str(want_rust)[:12]}")

        module = meta["module"]
        required_fns = meta["required_fns"]
        if not required_fns:
            errors.append(f"{stem}: no required_fns configured in scripts/check-cairn-wiring.py")
        if meta.get("auto_discovered"):
            wired_any = any(
                rel != rust_rel and has_real_call(body, module, fn_name, aliases)
                for fn_name in required_fns
                for rel, (body, aliases) in prod_bodies.items()
            )
            if not wired_any:
                errors.append(
                    f"{stem}: zero non-test production calls found for any exported `spawn_*` fn in `{rust_rel}` (proved-but-unwired)"
                )
        else:
            for fn_name in required_fns:
                callers = [
                    str(rel)
                    for rel, (body, aliases) in prod_bodies.items()
                    if rel != rust_rel and has_real_call(body, module, fn_name, aliases)
                ]
                if not callers:
                    errors.append(
                        f"{stem}: zero non-test production calls found for `{module}::{fn_name}(...)` / `{fn_name}(...)` (proved-but-unwired)"
                    )

        go_sibling = meta.get("go_sibling")
        want_go = proof.get("go_sha256")
        if has_sibling_node and go_sibling:
            if not isinstance(want_go, str) or re.fullmatch(r"[0-9a-f]{64}", want_go) is None:
                errors.append(
                    f"{stem}: proof missing a 64-hex go_sha256 for sibling ../spawn-node/{go_sibling} (sibling repo exists at {sibling_node})"
                )
            else:
                go_path = sibling_node / go_sibling
                if not go_path.is_file():
                    errors.append(
                        f"{stem}: sibling ../spawn-node/{go_sibling} missing (sibling repo exists at {sibling_node})"
                    )
                else:
                    go_hash = sha256_file(go_path)
                    go_checked += 1
                    if go_hash != want_go:
                        errors.append(
                            f"{stem}: sibling ../spawn-node/{go_sibling} sha256 {go_hash[:12]} != proof go_sha256 {want_go[:12]}"
                        )

    # SQL ghost-constant anchor ratchet: keep schema.sql defaults aligned with Cairn SSOT.
    schema = (ROOT / "crates/spawn-postgres/sql/schema.sql").read_text(encoding="utf-8")
    l0_ca = (cairn_dir / "l0_budget.ca").read_text(encoding="utf-8")
    lease_ca = (cairn_dir / "lease_fence.ca").read_text(encoding="utf-8")
    if "4096" in l0_ca and not re.search(
        r"v_headroom\s+bigint\s*:=\s*coalesce\([\s\S]{0,260}?,\s*4096\)", schema
    ):
        errors.append("sql-anchor: spawn_node_place default v_headroom drifted from l0_budget.ca (4096)")
    if "10000" in lease_ca and "300000" in lease_ca:
        if not re.search(r"between\s+10000\s+and\s+300000", schema):
            errors.append("sql-anchor: spawn_node_failover_policy bounds drifted from lease_fence.ca (10000..300000)")

    intent_ca_files = sorted((ROOT / "spec" / "intent").glob("*.ca"))
    all_ca_files = sorted(cairn_dir.glob("*.ca")) + intent_ca_files
    lint_status = run_optional_cairnc_lint(all_ca_files, errors)

    intent_count = len(intent_ca_files)
    if errors:
        for e in errors:
            print(f"check-cairn-wiring: FAIL: {e}", file=sys.stderr)
        return 1
    print(
        f"check-cairn-wiring: OK (wired_kernels={len(active_kernels)}/{len(on_disk)}, "
        f"sibling_go_checked={go_checked}, sql_anchors=2, spec_intent_audit_only={intent_count}, "
        f"cairnc_lint={lint_status})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

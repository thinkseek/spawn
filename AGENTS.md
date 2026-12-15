# Spawn Coding Agent Guide

## 1. Read First — Single Source of Truth (SSOT)
Read [docs/SPAWN-MANUAL.tree.md](./docs/SPAWN-MANUAL.tree.md) **before** designing or editing anything in `thinkseek/spawn`.
It is the sole design authority for this repository (and the cross-repo wire anchor with `thinkseek/spawn-node`).

Only the **9 markdown files** declared in `docs/SPAWN-MANUAL.tree.md` (`0_Authority_And_Doc_Manifest::Allowed_Docs_Manifest`) may exist under `docs/`:
- Design SSOT: [docs/SPAWN-MANUAL.tree.md](./docs/SPAWN-MANUAL.tree.md)
- Specialized contracts: [docs/api.md](./docs/api.md), [docs/node-protocol-v1.md](./docs/node-protocol-v1.md), [docs/spawn-ipc-v1.md](./docs/spawn-ipc-v1.md), [docs/config.md](./docs/config.md), [docs/storage.md](./docs/storage.md), [docs/d6-cas-v1.md](./docs/d6-cas-v1.md), [docs/upgrading.md](./docs/upgrading.md), [docs/feature-map.md](./docs/feature-map.md)

**Never** create extra or overlapping `.md` files under `docs/`.

## 2. Lockstep Maintenance Rules
- Keep `docs/SPAWN-MANUAL.tree.md`, affected contract sheets, and `docs/feature-map/registry.json` updated in the **same PR** as code changes (every tracked non-excluded file must belong to a feature).
- **Web UI `#/agents` Two-Screen Constitution**: Screen 1 (`#/agents`) is pure Swarm & Per-Node Guardian overview; Screen 2 (`#/agents?terminal=<node>/<local>`) is 100% standalone full-bleed `xterm.js` PTY only. Never mix sidebars, rails, composers, or activity feeds alongside the terminal, and never re-introduce banned tombstone files listed in `SPAWN-MANUAL.tree.md §6`.
- **`#/settings` Boundary**: Keep subscriptions strictly read-only live truth (no fake write forms, no raw Keep ID inputs).

## 3. Hard Guardrails
- **Commit hygiene**: Zero `Co-Authored-By` or AI attribution trailers; never use `ByteDance User` as author/committer.
- **Safety & secrets**: Zero plaintext secrets in code/docs/logs; `#![forbid(unsafe_code)]`; never use `rm -rf` in scripts (use `git rm` or Python `shutil.rmtree`).
- **Closed ADTs**: Write internally tagged `#[serde(tag = "...")]` unit variants as `Variant {}` (`tagged_unit_variant = 0`); avoid loose boolean Cartesian structs.
- **Protected boundaries**: Never edit `rsi/` or `scripts/rsi/`; never loosen ratchets in `scripts/code-health-watch.json`.

## 4. Required Verification Before Commit / Push
```bash
python3 -I scripts/check-docs.py
bash scripts/check-changed.sh
python3 -I scripts/check-code-health.py --enforce
```
When changing Rust crates or `docs/feature-map/registry.json`, isolate `CARGO_TARGET_DIR` (e.g. under `/data01`) and also run:
```bash
cargo run --bin spawn --locked -- features check --purity enforce --deps enforce
```

# Feature Map Mind Map

The Feature Map (`#/features`) defaults to an interactive **Mind Map** view over a mission's capabilities, while keeping the **State Columns** audit view one click away and preserving Spawn's core invariant: **the UI never derives capability state**. Every state (`planned`, `implemented`, `verified`, `live`) and its four independent booleans come straight from Spawn's server-side records in the split module `crates/spawn-cli/src/serve/feature_map/mod.rs` (API handler in `crates/spawn-cli/src/serve/feature_map/answer.rs`).

## 1. Architecture & Library Seams

| Layer | File | Responsibility |
| --- | --- | --- |
| Backend schema, validation & API | [`crates/spawn-cli/src/serve/feature_map/mod.rs`](../crates/spawn-cli/src/serve/feature_map/mod.rs) (split module directory; schema mapping in `feature_map/mapping.rs`, strict field/path/relation validation in `feature_map/fields.rs` and `feature_map/graph.rs`, handler in `feature_map/answer.rs`) | Parses optional `parent`, `kind`, `tags`, `files`, `relations` on each feature; enforces strict structural & cycle validation; emits per-feature fields and mission-level `graph` summary in `GET /api/features` |
| Normalized read model | [`web/src/features.ts`](../web/src/features.ts) | Normalizes all server fields (with backward-compatible defaults for older payloads) without deriving states |
| Pure graph & layout engine | [`web/src/featuresGraph.ts`](../web/src/featuresGraph.ts) + [`web/src/features-graph/`](../web/src/features-graph/layout.ts) (`layout.ts`, `spine.ts`, `tree.ts`, `types.ts`, `viewport.ts`) | Zero-React, zero-DOM module: mind-map tree construction, dense-mission auto-clustering & folding, bidirectional file index, typed-relation index, graph validation, search with ancestor expansion, and deterministic left-to-right Bezier layout |
| Interactive canvas | [`web/src/components/features/FeatureMindMap.tsx`](../web/src/components/features/FeatureMindMap.tsx) | Pan/zoom SVG + HTML canvas (drag from anywhere, cards included, with mouse, touch or pen; two-finger pinch; wheel zoom in proportion to the wheel's delta), expand/collapse controls with `+N` descendant badges, live search, relation-kind legend & toggles, and connected-subgraph hover/selection highlighting |
| Detail inspector | [`web/src/components/features/FeatureInspector.tsx`](../web/src/components/features/FeatureInspector.tsx) | Displays all 4 independent state booleans, hierarchy links, outgoing & incoming typed feature links (click to jump & focus), linked & shared multi-feature files (click any co-owner to jump), owner session timeline link, evidence, sources, gaps, and blockers |
| View shell | [`web/src/components/features/FeatureMapView.tsx`](../web/src/components/features/FeatureMapView.tsx) | Coordinates Mind Map (default), Dependencies, Architecture entities (`ArchitectureView.tsx`), States (with server-derived `iterating`/`stable`/`pending` filter chips) and Coverage views, mission switcher, and MissionBlocker / BacklogError / MappingError banners |

## 2. Backward-Compatible Schema Extensions

Each mapping feature accepts five optional fields (preserving existing `id`, `title`, `summary`, `sources`):

```json
{"features":[{"id":"feature-mindmap","title":"Feature Mind Map","parent":"dashboard-ui","kind":"initiative","tags":["web","graph"],
  "files":["web/src/features.ts","web/src/featuresGraph.ts"],"relations":[{"kind":"depends_on","target":"feature-map-api","label":"reads /api/features"}],
  "sources":[{"kind":"objective","objective":488}]}]}
```

### Field Reference

- **`parent`** (`string | null`): parent feature ID; **`kind`** (default `"capability"`): `domain | capability | initiative | slice | research-initiative | subsystem`.
- **`tags`** (`string[]`): lowercase `[a-z0-9-_]`, `<= 40 B` each, `<= 50`, deduplicated.
- **`files`** (`string[]`): normalized repo-relative POSIX paths (`<= 500`/feature, many-to-many across features).
- **`relations`** (`{kind, target, label?}[]`): directed links within the same mission (duplicate `(kind, target)` merged).

### Supported Relation Kinds

| Relation `kind` | Semantics | Acyclic Enforced? |
| --- | --- | --- |
| `depends_on` | Source requires target | Yes |
| `blocks` | Source prevents target from progressing | No |
| `implements` | Source implements specification/domain target | No |
| `extends` | Source builds on target | No |
| `relates_to` | Associative cross-reference | No |
| `supersedes` | Source replaces target | No |
| `verifies` | Source validates target | No |
| `documented_by` | Source is documented by target | No |
| `contains` | Source structurally contains target | Yes |

### Strict Validation Rules

`parse_mapping` and `validateFeatureGraph` reject unknown fields, self-links, dangling `parent`/`relation.target`, cycles in `parent`/`depends_on`/`contains`, and unsafe paths (`..`, leading `/`,
`\`, empty, control/NUL).

### Mission-Level `graph` Summary

`GET /api/features` emits `"graph": {"relations_total": 4, "files_indexed": 5, "shared_files": {"web/src/features.ts": [...]}, "hierarchy_roots": [...]}`.

## 3. Dense-Graph Layout Strategy

`buildFeatureMindMapTree` handles both explicit hierarchies (`parent` forest) and dense flat missions (`> 12` flat roots):
1. **Auto / By-state clustering**: extracts clusters from `tags[0]`, title prefix, `files[0]` dir, or keyword buckets (`>= 40%` coverage across `>= 2` groups; else groups by the 4 server states);
   clusters `> 12` leaves fold into objective-range sub-branches; initializes with only the Mission root expanded (`+N` badges).
2. **Deterministic L→R geometry**: post-order subtree height + pre-order vertical centering (zero overlap), horizontal Bezier hierarchy edges, curved/offset SVG relation arcs, ancestor
   auto-expansion on search and inspector jump.

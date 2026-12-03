// Ratchet for Wave 6 Slice 1 / issue #484 deliverable A: the framework layer
// under `web/src/framework/` is a self-contained, acyclic kernel. After the
// `ResourceStore` decoupling it must:
//
//   1. contain ZERO upward (`../`) import/export/dynamic-import specifiers
//      in any top-level `framework/*.ts` / `framework/*.tsx` — the prose in
//      comments that names `../validated.ts` / `../stream.ts` is not code
//      and must not count (the TypeScript AST below is comment-aware);
//   2. resolve every relative specifier to a real file inside framework/;
//   3. have an acyclic internal import graph (the kernel never loops);
//   4. keep `store.ts` itself import-free — every collaborator (reader,
//      fresh-signal marker, topic resolver, clocks, knobs) is injected;
//   5. keep the app-shell resource/triage modules named by the decouple
//      brief (`appStore`, `homeResource`, `taskGateResource`,
//      `causalTrace`, `triage`, `api`) free of cycles among themselves;
//   6. let `framework/index.ts` export `useKeyScrollAnchor` directly and
//      never re-export the app-shell `../keys.ts` / `../theme.ts` modules.
//
// The test parses sources with the TypeScript compiler API already used by
// the DOM-test loader preludes; it does not import any application module.

import assert from "node:assert/strict";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";

const ts = (await import("typescript")).default;

const TEST_DIR = dirname(fileURLToPath(import.meta.url));
const WEB_ROOT = resolve(TEST_DIR, "..");
const SRC_DIR = join(WEB_ROOT, "src");
const FRAMEWORK_DIR = join(SRC_DIR, "framework");

interface ModuleRef {
  specifier: string;
  kind: "import" | "export" | "dynamic";
  line: number;
}

/** Extract every module specifier from a source file via the TS AST.
 * Comments are never nodes, so header prose mentioning `../...` is ignored. */
function extractModuleRefs(filePath: string): ModuleRef[] {
  const source = readFileSync(filePath, "utf8");
  const scriptKind = filePath.endsWith(".tsx") ? ts.ScriptKind.TSX : ts.ScriptKind.TS;
  const sourceFile = ts.createSourceFile(filePath, source, ts.ScriptTarget.ES2022, true, scriptKind);
  const refs: ModuleRef[] = [];
  const lineOf = (node: ts.Node): number =>
    sourceFile.getLineAndCharacterOfPosition(node.getStart(sourceFile)).line + 1;

  const visit = (node: ts.Node): void => {
    if (ts.isImportDeclaration(node) && node.moduleSpecifier) {
      refs.push({ specifier: node.moduleSpecifier.text, kind: "import", line: lineOf(node) });
    } else if (ts.isExportDeclaration(node) && node.moduleSpecifier) {
      refs.push({ specifier: node.moduleSpecifier.text, kind: "export", line: lineOf(node) });
    } else if (
      ts.isCallExpression(node) &&
      node.expression.kind === ts.SyntaxKind.ImportKeyword &&
      node.arguments[0] &&
      ts.isStringLiteral(node.arguments[0])
    ) {
      refs.push({ specifier: node.arguments[0].text, kind: "dynamic", line: lineOf(node) });
    }
    ts.forEachChild(node, visit);
  };
  visit(sourceFile);
  return refs;
}

/** Resolve a relative specifier the way the bundler/Node loader does
 * (as-is, then `.ts`/`.tsx`, then directory `index.ts`/`index.tsx`). */
function resolveRelative(fromFile: string, specifier: string): string | null {
  const base = resolve(dirname(fromFile), specifier);
  const candidates = [
    base,
    `${base}.ts`,
    `${base}.tsx`,
    `${base}.d.ts`,
    join(base, "index.ts"),
    join(base, "index.tsx"),
  ];
  for (const candidate of candidates) {
    try {
      if (statSync(candidate).isFile()) return candidate;
    } catch {
      // Not present; try the next extension/index shape.
    }
  }
  return null;
}

function listFrameworkFiles(): string[] {
  return readdirSync(FRAMEWORK_DIR)
    .filter((name) => /\.(ts|tsx)$/.test(name))
    .map((name) => join(FRAMEWORK_DIR, name))
    .filter((file) => statSync(file).isFile())
    .sort();
}

/** DFS cycle search over an induced node set. Returns the cycle as an
 * ordered node list (first repeated node ... back to it), or null. */
function findCycle(nodes: readonly string[], edges: Map<string, string[]>): string[] | null {
  const nodeSet = new Set(nodes);
  const color = new Map<string, 0 | 1 | 2>();
  const stack: string[] = [];
  let cycle: string[] | null = null;

  const dfs = (node: string): void => {
    color.set(node, 1);
    stack.push(node);
    for (const next of edges.get(node) ?? []) {
      if (!nodeSet.has(next)) continue;
      const state = color.get(next) ?? 0;
      if (state === 1) {
        cycle = [...stack.slice(stack.indexOf(next)), next];
        return;
      }
      if (state === 0) {
        dfs(next);
        if (cycle) return;
      }
    }
    stack.pop();
    color.set(node, 2);
  };

  for (const node of nodes) {
    if ((color.get(node) ?? 0) === 0) {
      dfs(node);
      if (cycle) break;
    }
  }
  return cycle;
}

const FRAMEWORK_FILES = listFrameworkFiles();

test("framework layer: every relative specifier stays inside framework/ with no upward ../ import", () => {
  const violations: string[] = [];
  for (const file of FRAMEWORK_FILES) {
    const relativeFile = file.slice(WEB_ROOT.length + 1);
    for (const ref of extractModuleRefs(file)) {
      if (!ref.specifier.startsWith(".")) continue; // bare packages (react, …) are allowed
      if (ref.specifier.includes("../")) {
        violations.push(`${relativeFile}:${ref.line} ${ref.kind} "${ref.specifier}" uses an upward ../ path`);
        continue;
      }
      const resolved = resolveRelative(file, ref.specifier);
      if (!resolved) {
        violations.push(`${relativeFile}:${ref.line} ${ref.kind} "${ref.specifier}" does not resolve`);
        continue;
      }
      if (resolved !== FRAMEWORK_DIR && !resolved.startsWith(FRAMEWORK_DIR + "/")) {
        violations.push(
          `${relativeFile}:${ref.line} ${ref.kind} "${ref.specifier}" resolves outside framework/ -> ${resolved}`,
        );
      }
    }
  }
  assert.deepEqual(violations, [], "framework sources must be self-contained (comments are ignored by the AST)");
});

test("framework layer: the internal import graph is acyclic", () => {
  const edges = new Map<string, string[]>();
  for (const file of FRAMEWORK_FILES) {
    const targets: string[] = [];
    for (const ref of extractModuleRefs(file)) {
      if (!ref.specifier.startsWith(".")) continue;
      const resolved = resolveRelative(file, ref.specifier);
      if (resolved && FRAMEWORK_FILES.includes(resolved)) targets.push(resolved);
    }
    edges.set(file, [...new Set(targets)]);
  }
  const cycle = findCycle(FRAMEWORK_FILES, edges);
  assert.equal(cycle, null, `framework import cycle detected: ${cycle?.join(" -> ")}`);
});

test("framework/store.ts is a zero-import kernel with all collaborators injected", () => {
  const storeFile = join(FRAMEWORK_DIR, "store.ts");
  const refs = extractModuleRefs(storeFile);
  assert.deepEqual(
    refs,
    [],
    "store.ts must not import any module (reader/marker/resolver/clock are constructor deps)",
  );
});

test("the six app-shell decouple modules form an acyclic induced graph", () => {
  const SIX = [
    "appStore.ts",
    "homeResource.ts",
    "taskGateResource.ts",
    "causalTrace.ts",
    "triage.ts",
    "api.ts",
  ].map((name) => join(SRC_DIR, name));

  const edges = new Map<string, string[]>();
  for (const file of SIX) {
    const targets: string[] = [];
    for (const ref of extractModuleRefs(file)) {
      if (!ref.specifier.startsWith(".")) continue;
      const resolved = resolveRelative(file, ref.specifier);
      if (resolved && SIX.includes(resolved)) targets.push(resolved);
    }
    edges.set(file, [...new Set(targets)]);
  }

  // Teeth: the induced graph must actually contain the wiring the decouple
  // produced (otherwise the cycle check below could pass on an empty graph).
  const byName = (file: string): string => file.slice(SRC_DIR.length + 1);
  assert.deepEqual(
    (edges.get(join(SRC_DIR, "appStore.ts")) ?? []).map(byName),
    ["api.ts"],
    "appStore depends on the shared api reader/headers/fail only through the injected surface",
  );
  assert.deepEqual(
    (edges.get(join(SRC_DIR, "homeResource.ts")) ?? []).map(byName).sort(),
    ["api.ts", "appStore.ts"],
  );
  assert.deepEqual(
    (edges.get(join(SRC_DIR, "taskGateResource.ts")) ?? []).map(byName).sort(),
    ["api.ts", "appStore.ts"],
  );
  assert.deepEqual(edges.get(join(SRC_DIR, "causalTrace.ts")) ?? [], []);
  assert.deepEqual(edges.get(join(SRC_DIR, "triage.ts")) ?? [], []);
  assert.deepEqual(edges.get(join(SRC_DIR, "api.ts")) ?? [], []);

  const cycle = findCycle(SIX, edges);
  assert.equal(cycle, null, `app-shell module cycle detected: ${cycle?.map(byName).join(" -> ")}`);
});

test("framework/index.ts exports useKeyScrollAnchor directly and drops the keys/theme re-exports", () => {
  const indexFile = join(FRAMEWORK_DIR, "index.ts");
  const source = readFileSync(indexFile, "utf8");
  const refs = extractModuleRefs(indexFile);

  const anchorExport = refs.find((ref) => ref.kind === "export" && ref.specifier === "./useKeyScrollAnchor.ts");
  assert.ok(anchorExport, "the barrel re-exports the anchor hook from ./useKeyScrollAnchor.ts");

  // The named export list must include the hook itself (not only its type).
  const sourceFile = ts.createSourceFile(indexFile, source, ts.ScriptTarget.ES2022, true, ts.ScriptKind.TS);
  let exportsHook = false;
  const visit = (node: ts.Node): void => {
    if (ts.isExportDeclaration(node) && node.moduleSpecifier?.text === "./useKeyScrollAnchor.ts" && node.exportClause) {
      if (ts.isNamedExports(node.exportClause)) {
        // Two declarations share this specifier (the value hook and its type);
        // accumulate rather than overwrite.
        if (node.exportClause.elements.some((element) => element.name.text === "useKeyScrollAnchor")) {
          exportsHook = true;
        }
      }
    }
    ts.forEachChild(node, visit);
  };
  visit(sourceFile);
  assert.ok(exportsHook, "`export { useKeyScrollAnchor } from \"./useKeyScrollAnchor.ts\"` is present");

  const upwardShellReexport = refs.filter(
    (ref) => ref.specifier.includes("../") && /(keys|theme)/.test(ref.specifier),
  );
  assert.deepEqual(upwardShellReexport, [], "the barrel must not re-export ../keys.ts or ../theme.ts");
  assert.ok(
    !/export\s*\{[^}]*\}\s*from\s*["']\.\.\/(keys|theme)(\.ts)?["']/.test(source),
    "no keys/theme re-export statement may remain in framework/index.ts",
  );
});

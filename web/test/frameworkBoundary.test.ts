// Ratchet for Wave 6 Slice 1 / issue #484 (framework decouple) and Wave 6
// Slice 2 (delete-first polling unification): the framework layer under
// `web/src/framework/` is a self-contained, acyclic kernel, and the
// app-shell poll modules form a pinned acyclic induced graph with the
// unified `storePoll` hook at its centre.
//
// The AST extraction is comment-aware (comments are never nodes) and sees
// every way a module specifier can appear in TypeScript source:
//
//   1. static `import ... from "..."` / `export ... from "..."`;
//   2. plain-string dynamic `import("...")`;
//   3. template-literal dynamic `import(\`...\`)` — both a plain template
//      (no substitutions, resolved as a static specifier) and an
//      interpolated template (the static head is recorded; an upward
//      `../` head is still a boundary violation);
//   4. `ts.isImportTypeNode` type-position imports (`import("./x").T`).
//
// The ratchet then pins:
//
//   A. every relative specifier in the RECURSIVE framework tree stays
//      inside `framework/` with no upward `../` path and resolves to a
//      real file;
//   B. the recursive framework internal graph is acyclic;
//   C. `framework/store.ts` itself is import-free — every collaborator
//      (reader, fresh-signal marker, topic resolver, clocks, knobs) is
//      injected;
//   D. the AST extractor actually sees template/import-type specifiers
//      (teeth for the new branches);
//   E. the seven app-shell poll modules — `appStore`, `storePoll`,
//      `homeResource`, `taskGateResource`, `causalTrace`, `triage`,
//      `api` — form the exact pinned induced edge map and no cycle;
//   F. `api.ts` remains the low-level reader leaf: it must not import
//      `./framework/*`, `./appStore`, or `./storePoll`, it must carry ZERO
//      `"react"` module imports (the deleted `useLiveStatus` was the last
//      `useSyncExternalStore` user and the deleted legacy poll family was the
//      last `useEffect`/`useRef`/`useState` user), and the deleted legacy
//      `usePoll` identifier must never return as an export, declaration,
//      import binding or call;
//   G. `framework/index.ts` exports `useKeyScrollAnchor` directly and
//      never re-exports the app-shell `../keys.ts` / `../theme.ts`.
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

type ModuleRefKind =
  | "import"
  | "export"
  | "dynamic"
  | "dynamic-template"
  | "import-type";

interface ModuleRef {
  specifier: string;
  kind: ModuleRefKind;
  line: number;
  /** Set for interpolated template dynamic imports; `specifier` is the
   *  static template head before the first `${...}`. */
  interpolated?: boolean;
}

/** Extract every module specifier from source via the TS AST.
 * Comments are never nodes, so header prose mentioning `../...` is ignored. */
function collectModuleRefs(source: string, filePath: string): ModuleRef[] {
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
      node.arguments[0]
    ) {
      const arg = node.arguments[0];
      if (ts.isStringLiteral(arg)) {
        refs.push({ specifier: arg.text, kind: "dynamic", line: lineOf(node) });
      } else if (ts.isNoSubstitutionTemplateLiteral(arg)) {
        // `import("./plain.ts")` written as a backtick template with no `${}`.
        refs.push({ specifier: arg.text, kind: "dynamic", line: lineOf(node) });
      } else if (ts.isTemplateExpression(arg)) {
        // Interpolated: only the static head is knowable; record it so the
        // boundary ratchet still inspects the call.
        refs.push({
          specifier: arg.head.text,
          kind: "dynamic-template",
          line: lineOf(node),
          interpolated: true,
        });
      }
    } else if (ts.isImportTypeNode(node)) {
      // Type-position `import("./x.ts").Thing` (TS 5.x wraps the string in a
      // LiteralTypeNode; tolerate a bare StringLiteral too).
      const argument = node.argument as ts.StringLiteral | ts.LiteralTypeNode;
      const specifier = ts.isStringLiteral(argument)
        ? argument.text
        : ts.isLiteralTypeNode(argument) && ts.isStringLiteral(argument.literal)
          ? argument.literal.text
          : null;
      if (specifier !== null) {
        refs.push({ specifier, kind: "import-type", line: lineOf(node) });
      }
    }
    ts.forEachChild(node, visit);
  };
  visit(sourceFile);
  return refs;
}

function extractModuleRefs(filePath: string): ModuleRef[] {
  return collectModuleRefs(readFileSync(filePath, "utf8"), filePath);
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

/** Recursively list every `.ts`/`.tsx` file under the framework tree. */
function listFrameworkFiles(): string[] {
  const files: string[] = [];
  const walk = (dir: string): void => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const full = join(dir, entry.name);
      if (entry.isDirectory()) {
        walk(full);
      } else if (entry.isFile() && /\.(ts|tsx)$/.test(entry.name)) {
        files.push(full);
      }
    }
  };
  walk(FRAMEWORK_DIR);
  return files.sort();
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

test("framework layer: every relative specifier (recursive tree, all import forms) stays inside framework/ with no upward ../ import", () => {
  assert.ok(FRAMEWORK_FILES.length >= 7, `framework tree has the kernel modules (found ${FRAMEWORK_FILES.length})`);
  const violations: string[] = [];
  for (const file of FRAMEWORK_FILES) {
    const relativeFile = file.slice(WEB_ROOT.length + 1);
    for (const ref of extractModuleRefs(file)) {
      if (!ref.specifier.startsWith(".")) continue; // bare packages (react, …) are allowed
      if (ref.interpolated) {
        // Only the template head is static; an upward prefix is an escape
        // no matter what the interpolation span evaluates to.
        if (ref.specifier.includes("../")) {
          violations.push(
            `${relativeFile}:${ref.line} ${ref.kind} head "${ref.specifier}" uses an upward ../ path`,
          );
        }
        continue;
      }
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

test("framework layer: the recursive internal import graph is acyclic", () => {
  const edges = new Map<string, string[]>();
  for (const file of FRAMEWORK_FILES) {
    const targets: string[] = [];
    for (const ref of extractModuleRefs(file)) {
      if (ref.interpolated || !ref.specifier.startsWith(".")) continue;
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

test("the AST extractor sees plain-string, plain-template and interpolated dynamic imports plus import-type nodes", () => {
  const synthetic = `
import { a } from "./imp.ts";
export { b } from "./exp.ts";
const plain = import("./dyn.ts");
const templated = import(\`./tpl.ts\`);
const interpolated = import(\`./dir/\${name}.ts\`);
type OfType = import("./itype.ts").Foo;
`;
  const refs = collectModuleRefs(synthetic, "/virtual/framework/synthetic.ts");
  const bySpec = new Map(refs.map((ref) => [ref.specifier, ref]));
  assert.equal(bySpec.get("./imp.ts")?.kind, "import");
  assert.equal(bySpec.get("./exp.ts")?.kind, "export");
  assert.equal(bySpec.get("./dyn.ts")?.kind, "dynamic");
  assert.equal(bySpec.get("./tpl.ts")?.kind, "dynamic", "a substitution-free template literal is a static specifier");
  const interp = bySpec.get("./dir/");
  assert.equal(interp?.kind, "dynamic-template");
  assert.equal(interp?.interpolated, true);
  assert.equal(bySpec.get("./itype.ts")?.kind, "import-type", "type-position import() is inspected");
});

test("the seven app-shell poll modules form the pinned acyclic induced graph", () => {
  const SEVEN = [
    "appStore.ts",
    "storePoll.ts",
    "homeResource.ts",
    "taskGateResource.ts",
    "causalTrace.ts",
    "triage.ts",
    "api.ts",
  ].map((name) => join(SRC_DIR, name));
  const sevenSet = new Set(SEVEN);

  const edges = new Map<string, string[]>();
  for (const file of SEVEN) {
    const targets: string[] = [];
    for (const ref of extractModuleRefs(file)) {
      if (ref.interpolated || !ref.specifier.startsWith(".")) continue;
      const resolved = resolveRelative(file, ref.specifier);
      if (resolved && sevenSet.has(resolved)) targets.push(resolved);
    }
    edges.set(file, [...new Set(targets)].sort());
  }

  const byName = (file: string): string => file.slice(SRC_DIR.length + 1);
  const actual = Object.fromEntries(
    SEVEN.map((file) => [byName(file), (edges.get(file) ?? []).map(byName)]),
  ) as Record<string, string[]>;

  // Exact induced wiring after the delete-first unification:
  //   appStore is the singleton kernel bridge and reaches the shared api
  //   reader leaf; storePoll is the thin React projection over appStore;
  //   the two URL resource bindings use appStore + the shared PollResult
  //   type from storePoll; causalTrace/triage are pure model modules and
  //   api is the low-level reader — none of them point back into the poll
  //   stack inside this induced set.
  assert.deepEqual(actual, {
    "appStore.ts": ["api.ts"],
    "storePoll.ts": ["appStore.ts"],
    "homeResource.ts": ["appStore.ts", "storePoll.ts"],
    "taskGateResource.ts": ["appStore.ts", "storePoll.ts"],
    "causalTrace.ts": [],
    "triage.ts": [],
    "api.ts": [],
  });

  const cycle = findCycle(SEVEN, edges);
  assert.equal(cycle, null, `app-shell module cycle detected: ${cycle?.map(byName).join(" -> ")}`);
});

test("api.ts is the low-level reader leaf: no framework/appStore/storePoll edge and no legacy usePoll identifier", () => {
  const apiFile = join(SRC_DIR, "api.ts");
  const violations: string[] = [];

  for (const ref of extractModuleRefs(apiFile)) {
    if (!ref.specifier.startsWith(".")) continue;
    if (ref.specifier.startsWith("./framework/") || ref.specifier.startsWith("../framework/")) {
      violations.push(`api.ts:${ref.line} ${ref.kind} "${ref.specifier}" must not reach the framework kernel`);
      continue;
    }
    const resolved = resolveRelative(apiFile, ref.specifier);
    if (
      resolved === join(SRC_DIR, "appStore.ts") ||
      resolved === join(SRC_DIR, "storePoll.ts") ||
      (resolved !== null && resolved.startsWith(FRAMEWORK_DIR + "/"))
    ) {
      violations.push(
        `api.ts:${ref.line} ${ref.kind} "${ref.specifier}" -> ${resolved} would invert the poll-stack dependency`,
      );
    }
  }

  // AST teeth for the deleted legacy hook: every identifier node named
  // `usePoll` — function declaration, variable binding, import binding,
  // export specifier or call callee — is a violation. Comments and string
  // literals are not identifier nodes and do not count.
  const source = readFileSync(apiFile, "utf8");
  const sourceFile = ts.createSourceFile(apiFile, source, ts.ScriptTarget.ES2022, true, ts.ScriptKind.TS);
  const lineOf = (node: ts.Node): number =>
    sourceFile.getLineAndCharacterOfPosition(node.getStart(sourceFile)).line + 1;
  const visitIdentifiers = (node: ts.Node): void => {
    if (ts.isIdentifier(node) && node.text === "usePoll") {
      violations.push(`api.ts:${lineOf(node)} contains the deleted legacy usePoll identifier`);
    }
    ts.forEachChild(node, visitIdentifiers);
  };
  visitIdentifiers(sourceFile);

  assert.deepEqual(violations, [], "api.ts must stay a leaf below the unified poll stack");

  // Post-#501 rebase ratchet: #501 deleted `useLiveStatus` (the last
  // `useSyncExternalStore` consumer) and Slice 2 deleted the legacy poll
  // family (the last `useEffect`/`useRef`/`useState` consumers), so the
  // HTTP transport leaf must never import React again. Walk the AST for
  // every static import module specifier and pin the exact bare `"react"`
  // specifier to absent.
  const specifiers: string[] = [];
  const collectImportSpecifiers = (node: ts.Node): void => {
    if (ts.isImportDeclaration(node) && node.moduleSpecifier) {
      specifiers.push(node.moduleSpecifier.text);
    }
    ts.forEachChild(node, collectImportSpecifiers);
  };
  collectImportSpecifiers(sourceFile);
  assert.ok(
    !specifiers.includes("react"),
    `api.ts must have zero "react" module imports; found react specifiers: ${specifiers
      .filter((specifier) => specifier === "react")
      .join(", ")}`,
  );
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

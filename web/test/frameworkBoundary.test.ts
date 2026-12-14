// Ratchet for framework isolation, acyclicity, and the pinned 7-module poll stack.
import assert from "node:assert/strict";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";

const ts = (await import("typescript")).default;
const WEB_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const SRC_DIR = join(WEB_ROOT, "src");
const FRAMEWORK_DIR = join(SRC_DIR, "framework");

type ModuleRefKind = "import" | "export" | "dynamic" | "dynamic-template" | "import-type";
interface ModuleRef {
  specifier: string;
  kind: ModuleRefKind;
  line: number;
  interpolated?: boolean;
}

const parseFile = (filePath: string, source = readFileSync(filePath, "utf8")) =>
  ts.createSourceFile(
    filePath,
    source,
    ts.ScriptTarget.ES2022,
    true,
    filePath.endsWith(".tsx") ? ts.ScriptKind.TSX : ts.ScriptKind.TS,
  );

function collectModuleRefs(source: string, filePath: string): ModuleRef[] {
  const sf = parseFile(filePath, source);
  const refs: ModuleRef[] = [];
  const lineOf = (n: ts.Node) => sf.getLineAndCharacterOfPosition(n.getStart(sf)).line + 1;
  const visit = (node: ts.Node): void => {
    if ((ts.isImportDeclaration(node) || ts.isExportDeclaration(node)) && node.moduleSpecifier) {
      refs.push({
        specifier: (node.moduleSpecifier as ts.StringLiteral).text,
        kind: ts.isImportDeclaration(node) ? "import" : "export",
        line: lineOf(node),
      });
    } else if (ts.isCallExpression(node) && node.expression.kind === ts.SyntaxKind.ImportKeyword && node.arguments[0]) {
      const arg = node.arguments[0];
      if (ts.isStringLiteral(arg) || ts.isNoSubstitutionTemplateLiteral(arg)) {
        refs.push({ specifier: arg.text, kind: "dynamic", line: lineOf(node) });
      } else if (ts.isTemplateExpression(arg)) {
        refs.push({ specifier: arg.head.text, kind: "dynamic-template", line: lineOf(node), interpolated: true });
      }
    } else if (ts.isImportTypeNode(node)) {
      const arg = node.argument as ts.StringLiteral | ts.LiteralTypeNode;
      const spec = ts.isStringLiteral(arg)
        ? arg.text
        : ts.isLiteralTypeNode(arg) && ts.isStringLiteral(arg.literal)
          ? arg.literal.text
          : null;
      if (spec !== null) refs.push({ specifier: spec, kind: "import-type", line: lineOf(node) });
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);
  return refs;
}

const extractModuleRefs = (filePath: string) => collectModuleRefs(readFileSync(filePath, "utf8"), filePath);

function resolveRelative(fromFile: string, specifier: string): string | null {
  const base = resolve(dirname(fromFile), specifier);
  for (const c of [base, `${base}.ts`, `${base}.tsx`, `${base}.d.ts`, join(base, "index.ts"), join(base, "index.tsx")]) {
    try {
      if (statSync(c).isFile()) return c;
    } catch {
      /* next candidate */
    }
  }
  return null;
}

function listFrameworkFiles(): string[] {
  const files: string[] = [];
  const walk = (dir: string): void => {
    for (const e of readdirSync(dir, { withFileTypes: true })) {
      const full = join(dir, e.name);
      if (e.isDirectory()) walk(full);
      else if (e.isFile() && /\.(ts|tsx)$/.test(e.name)) files.push(full);
    }
  };
  walk(FRAMEWORK_DIR);
  return files.sort();
}

function buildInducedEdges(files: readonly string[]): Map<string, string[]> {
  const set = new Set(files);
  const edges = new Map<string, string[]>();
  for (const file of files) {
    const targets: string[] = [];
    for (const ref of extractModuleRefs(file)) {
      if (ref.interpolated || !ref.specifier.startsWith(".")) continue;
      const resolved = resolveRelative(file, ref.specifier);
      if (resolved && set.has(resolved)) targets.push(resolved);
    }
    edges.set(file, [...new Set(targets)].sort());
  }
  return edges;
}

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
      const st = color.get(next) ?? 0;
      if (st === 1) {
        cycle = [...stack.slice(stack.indexOf(next)), next];
        return;
      }
      if (st === 0) {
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
  assert.ok(FRAMEWORK_FILES.length >= 7, `expected >=7 framework files (found ${FRAMEWORK_FILES.length})`);
  const violations: string[] = [];
  for (const file of FRAMEWORK_FILES) {
    const rel = file.slice(WEB_ROOT.length + 1);
    for (const ref of extractModuleRefs(file)) {
      if (!ref.specifier.startsWith(".")) continue;
      if (ref.specifier.includes("../")) {
        violations.push(`${rel}:${ref.line} ${ref.kind} "${ref.specifier}" uses ../`);
        continue;
      }
      if (ref.interpolated) continue;
      const resolved = resolveRelative(file, ref.specifier);
      if (!resolved) violations.push(`${rel}:${ref.line} ${ref.kind} "${ref.specifier}" does not resolve`);
      else if (resolved !== FRAMEWORK_DIR && !resolved.startsWith(`${FRAMEWORK_DIR}/`)) {
        violations.push(`${rel}:${ref.line} ${ref.kind} "${ref.specifier}" resolves outside framework/ -> ${resolved}`);
      }
    }
  }
  assert.deepEqual(violations, [], "framework sources must be self-contained");
});

test("framework layer: the recursive internal import graph is acyclic", () => {
  const cycle = findCycle(FRAMEWORK_FILES, buildInducedEdges(FRAMEWORK_FILES));
  assert.equal(cycle, null, `framework import cycle detected: ${cycle?.join(" -> ")}`);
});

test("framework/store.ts is a zero-import kernel with all collaborators injected", () => {
  assert.deepEqual(extractModuleRefs(join(FRAMEWORK_DIR, "store.ts")), [], "store.ts must be import-free");
});

test("the AST extractor sees plain-string, plain-template and interpolated dynamic imports plus import-type nodes", () => {
  const synthetic = [
    'import { a } from "./imp.ts";',
    'export { b } from "./exp.ts";',
    'const plain = import("./dyn.ts");',
    "const templated = import(`./tpl.ts`);",
    "const interpolated = import(`./dir/${name}.ts`);",
    'type OfType = import("./itype.ts").Foo;',
  ].join("\n");
  const bySpec = new Map(collectModuleRefs(synthetic, "/virtual/framework/synthetic.ts").map((r) => [r.specifier, r]));
  assert.equal(bySpec.get("./imp.ts")?.kind, "import");
  assert.equal(bySpec.get("./exp.ts")?.kind, "export");
  assert.equal(bySpec.get("./dyn.ts")?.kind, "dynamic");
  assert.equal(bySpec.get("./tpl.ts")?.kind, "dynamic");
  assert.equal(bySpec.get("./dir/")?.kind, "dynamic-template");
  assert.equal(bySpec.get("./dir/")?.interpolated, true);
  assert.equal(bySpec.get("./itype.ts")?.kind, "import-type");
});

test("the seven app-shell poll modules form the pinned acyclic induced graph", () => {
  const SEVEN = ["appStore.ts", "storePoll.ts", "homeResource.ts", "taskGateResource.ts", "causalTrace.ts", "triage.ts", "api.ts"]
    .map((n) => join(SRC_DIR, n));
  const edges = buildInducedEdges(SEVEN);
  const byName = (f: string) => f.slice(SRC_DIR.length + 1);
  const actual = Object.fromEntries(SEVEN.map((f) => [byName(f), (edges.get(f) ?? []).map(byName)]));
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
  assert.equal(cycle, null, `app-shell cycle: ${cycle?.map(byName).join(" -> ")}`);
});

test("api.ts is the low-level reader leaf: no framework/appStore/storePoll edge and no legacy usePoll identifier", () => {
  const apiFile = join(SRC_DIR, "api.ts");
  const refs = extractModuleRefs(apiFile);
  const violations: string[] = [];
  for (const ref of refs) {
    if (!ref.specifier.startsWith(".")) continue;
    const resolved = resolveRelative(apiFile, ref.specifier);
    if (
      ref.specifier.startsWith("./framework/") ||
      ref.specifier.startsWith("../framework/") ||
      resolved === join(SRC_DIR, "appStore.ts") ||
      resolved === join(SRC_DIR, "storePoll.ts") ||
      (resolved !== null && resolved.startsWith(`${FRAMEWORK_DIR}/`))
    ) {
      violations.push(`api.ts:${ref.line} ${ref.kind} "${ref.specifier}"`);
    }
  }
  const sf = parseFile(apiFile);
  const visit = (n: ts.Node): void => {
    if (ts.isIdentifier(n) && n.text === "usePoll") {
      const line = sf.getLineAndCharacterOfPosition(n.getStart(sf)).line + 1;
      violations.push(`api.ts:${line} legacy usePoll identifier`);
    }
    ts.forEachChild(n, visit);
  };
  visit(sf);
  assert.deepEqual(violations, [], "api.ts must stay a leaf below the unified poll stack");
  assert.equal(refs.some((r) => r.kind === "import" && r.specifier === "react"), false, 'api.ts must have zero "react" imports');
});

test("framework/index.ts exports useKeyScrollAnchor directly and drops the keys/theme re-exports", () => {
  const indexFile = join(FRAMEWORK_DIR, "index.ts");
  const source = readFileSync(indexFile, "utf8");
  const refs = extractModuleRefs(indexFile);
  assert.ok(refs.some((r) => r.kind === "export" && r.specifier === "./useKeyScrollAnchor.ts"));
  let exportsHook = false;
  const visit = (n: ts.Node): void => {
    if (
      ts.isExportDeclaration(n) &&
      (n.moduleSpecifier as ts.StringLiteral | undefined)?.text === "./useKeyScrollAnchor.ts" &&
      n.exportClause &&
      ts.isNamedExports(n.exportClause) &&
      n.exportClause.elements.some((el) => el.name.text === "useKeyScrollAnchor")
    ) {
      exportsHook = true;
    }
    ts.forEachChild(n, visit);
  };
  visit(parseFile(indexFile, source));
  assert.ok(exportsHook, "useKeyScrollAnchor value export must be present");
  assert.deepEqual(refs.filter((r) => r.specifier.includes("../") && /(keys|theme)/.test(r.specifier)), []);
  assert.ok(!/export\s*\{[^}]*\}\s*from\s*["']\.\.\/(keys|theme)(\.ts)?["']/.test(source));
});

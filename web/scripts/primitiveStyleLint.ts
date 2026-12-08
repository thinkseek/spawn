// The UI primitive style lint (#624). A call site of a primitive from
// web/src/components/ui/ (affectUI, third-party) or web/src/components/aui/
// (Spawn's compositions of it) may place it (width, height, flex, grid,
// spacing, position) but not re-skin it: no background, border, radius,
// shadow, ring or colour classes (`skin_override`) and no font size, weight,
// family, leading or tracking classes (`typography_override`) in its
// `className`. A new look is a `variant`/`size` of the primitive. A call
// site that must override anyway names its reason in a comment on the line
// before the element or on the attribute's line:
//
//   {/* primitive-style-allow: <reason> */}
//
//   node scripts/primitiveStyleLint.ts [src-dir]   (exit 1 on a violation)
//
// The whole tree is also checked by web/test/primitiveStyleLint.test.ts, so
// the gate's `node --test` (rsi/scenarios/check-web.sh) enforces it. The
// parser is the TypeScript compiler web/ already depends on: no package is
// added.
import { readdirSync, readFileSync } from "node:fs";
import { dirname, join, relative, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";

import ts from "typescript";

export type PrimitiveClassViolation =
  | { readonly kind: "skin_override"; readonly component: string; readonly token: string; readonly line: number }
  | { readonly kind: "typography_override"; readonly component: string; readonly token: string; readonly line: number };

export type PrimitiveClassViolationKind = PrimitiveClassViolation["kind"];

export const ALLOW_MARKER = "primitive-style-allow:";
const ALLOW_RE = /primitive-style-allow:\s*\S/;

const PRIMITIVE_DIRS = ["components/ui", "components/aui"] as const;

// Tailwind's font-size scale and Spawn's own (styles/tokens.css @theme).
const TEXT_SIZES = new Set([
  "xs", "sm", "base", "lg", "xl", "2xl", "3xl", "4xl", "5xl", "6xl", "7xl", "8xl", "9xl",
  "micro", "caption", "label", "body", "body-lg", "title-sm", "title", "title-lg", "display-sm", "display",
]);
// text-* that is neither a size nor a colour: alignment, wrapping, overflow.
const TEXT_LAYOUT = new Set([
  "left", "center", "right", "justify", "start", "end",
  "ellipsis", "clip", "wrap", "nowrap", "balance", "pretty",
]);
const TYPOGRAPHY_WORDS = new Set([
  "uppercase", "lowercase", "capitalize", "normal-case", "italic", "not-italic",
  "antialiased", "subpixel-antialiased",
]);
// border-* that lays a table out rather than drawing a line.
const BORDER_LAYOUT = new Set(["border-collapse", "border-separate"]);

/** The utility a class names, without its variants (`md:`, `hover:`, ...),
 * its important mark and its negative sign. */
export function utilityOf(token: string): string {
  let depth = 0;
  let start = 0;
  for (let i = 0; i < token.length; i += 1) {
    const c = token[i];
    if (c === "[" || c === "(") depth += 1;
    else if (c === "]" || c === ")") depth -= 1;
    else if (c === ":" && depth === 0) start = i + 1;
  }
  return token.slice(start).replace(/^!/, "").replace(/!$/, "").replace(/^-/, "");
}

/** What a class overrides on a primitive, or null when it only places it. */
export function classifyClassToken(token: string): PrimitiveClassViolationKind | null {
  const u = utilityOf(token);
  if (u === "") return null;
  if (TYPOGRAPHY_WORDS.has(u)) return "typography_override";
  if (/^(font|leading|tracking)-/.test(u)) return "typography_override";
  if (u.startsWith("text-")) {
    const rest = u.slice(5);
    if (TEXT_LAYOUT.has(rest)) return null;
    if (TEXT_SIZES.has(rest.split("/")[0]!)) return "typography_override";
    if (/^\[(?:length:)?[\d.]+(?:px|rem|em|%|vw|vh|ch)?\]$/.test(rest)) return "typography_override";
    return "skin_override";
  }
  if (BORDER_LAYOUT.has(u) || u.startsWith("border-spacing")) return null;
  if (/^(bg|from|via|to|border|divide|rounded|shadow|inset-shadow|ring|inset-ring|outline|fill|stroke|decoration|accent|caret)(-|$)/.test(u)) {
    return "skin_override";
  }
  return null;
}

function isPrimitiveModule(fromFile: string, specifier: string, srcRoot: string): boolean {
  if (!specifier.startsWith(".")) return false;
  const target = resolve(dirname(fromFile), specifier);
  return PRIMITIVE_DIRS.some((dir) => target.startsWith(join(srcRoot, dir) + sep));
}

function primitiveNames(sf: ts.SourceFile, fileName: string, srcRoot: string): Set<string> {
  const names = new Set<string>();
  for (const statement of sf.statements) {
    if (!ts.isImportDeclaration(statement) || !ts.isStringLiteral(statement.moduleSpecifier)) continue;
    if (!isPrimitiveModule(fileName, statement.moduleSpecifier.text, srcRoot)) continue;
    const clause = statement.importClause;
    if (!clause || clause.isTypeOnly) continue;
    if (clause.name) names.add(clause.name.text);
    const bindings = clause.namedBindings;
    if (bindings && ts.isNamedImports(bindings)) {
      for (const element of bindings.elements) if (!element.isTypeOnly) names.add(element.name.text);
    }
  }
  return names;
}

function classStrings(node: ts.Node, out: ts.Node[]): void {
  if (
    ts.isStringLiteral(node) ||
    ts.isNoSubstitutionTemplateLiteral(node) ||
    ts.isTemplateHead(node) ||
    ts.isTemplateMiddle(node) ||
    ts.isTemplateTail(node)
  ) {
    out.push(node);
    return;
  }
  node.forEachChild((child) => classStrings(child, out));
}

/** Every override in one source file's primitive call sites. `srcRoot` is
 * web/src, against which the file's relative imports are resolved. */
export function lintPrimitiveClassNames(fileName: string, source: string, srcRoot: string): PrimitiveClassViolation[] {
  const sf = ts.createSourceFile(fileName, source, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
  const names = primitiveNames(sf, resolve(fileName), resolve(srcRoot));
  if (names.size === 0) return [];
  const lines = source.split("\n");
  const lineOf = (pos: number) => sf.getLineAndCharacterOfPosition(pos).line;
  const violations: PrimitiveClassViolation[] = [];

  const visit = (node: ts.Node): void => {
    if ((ts.isJsxOpeningElement(node) || ts.isJsxSelfClosingElement(node)) && ts.isIdentifier(node.tagName)) {
      const component = node.tagName.text;
      if (names.has(component)) {
        const elementLine = lineOf(node.getStart(sf));
        for (const attribute of node.attributes.properties) {
          if (!ts.isJsxAttribute(attribute) || attribute.name.getText(sf) !== "className" || !attribute.initializer) continue;
          const attrLine = lineOf(attribute.getStart(sf));
          const allowed = lines
            .slice(Math.max(0, elementLine - 1), attrLine + 1)
            .some((text) => ALLOW_RE.test(text));
          if (allowed) continue;
          const literals: ts.Node[] = [];
          classStrings(attribute.initializer, literals);
          for (const literal of literals) {
            const text = (literal as ts.LiteralLikeNode).text;
            for (const token of text.split(/\s+/)) {
              const kind = classifyClassToken(token);
              if (kind !== null) violations.push({ kind, component, token, line: lineOf(literal.getStart(sf)) + 1 });
            }
          }
        }
      }
    }
    node.forEachChild(visit);
  };
  visit(sf);
  return violations;
}

export interface FileViolation {
  readonly file: string;
  readonly violation: PrimitiveClassViolation;
}

function sourceFiles(dir: string): string[] {
  const out: string[] = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) out.push(...sourceFiles(path));
    else if (/\.tsx?$/.test(entry.name) && !entry.name.endsWith(".d.ts")) out.push(path);
  }
  return out.sort();
}

/** The whole tree under `srcRoot`, but the third-party primitives themselves. */
export function lintTree(srcRoot: string): { readonly files: number; readonly violations: FileViolation[] } {
  const root = resolve(srcRoot);
  const vendored = join(root, "components", "ui") + sep;
  const files = sourceFiles(root).filter((file) => !file.startsWith(vendored));
  const violations = files.flatMap((file) =>
    lintPrimitiveClassNames(file, readFileSync(file, "utf8"), root).map((violation) => ({
      file: relative(root, file),
      violation,
    })),
  );
  return { files: files.length, violations };
}

export function formatViolation({ file, violation }: FileViolation): string {
  return `${file}:${violation.line}: <${violation.component} className="${violation.token}"> ${violation.kind}`;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const srcRoot = process.argv[2] ?? fileURLToPath(new URL("../src/", import.meta.url));
  const { files, violations } = lintTree(srcRoot);
  for (const v of violations) console.error(formatViolation(v));
  console.log(`primitive-style-lint: ${files} files, ${violations.length} violations`);
  if (violations.length > 0) {
    console.error(`a primitive takes layout classes only; add a variant/size, or ${ALLOW_MARKER} <reason>`);
    process.exit(1);
  }
}

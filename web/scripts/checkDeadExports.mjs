#!/usr/bin/env node
// Web dead-export and orphan-file gate.
//   1. web-orphan-file: a web/src module (.ts/.tsx/.css) unreachable from
//      web/src/main.tsx (+ web/index.html scripts) via static, re-export,
//      dynamic import() and CSS @import edges; web-allowlist-stale: an
//      ALLOWLIST entry that is missing or has become reachable.
//   2. web-dead-export: an exported declaration in web/src whose
//      LanguageService.findReferences yields nothing beyond its own
//      declaration, across the tsconfig program plus web/test/**/*.ts.
// Usage: node web/scripts/checkDeadExports.mjs [--enforce] [--json] [--root <repo>]
import { existsSync, readFileSync, readdirSync, statSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join, relative, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";

const ts = createRequire(import.meta.url)("typescript");

// Files kept alive by scenarios, contracts or tests rather than the app graph
// (homeLegacy.ts is reachable through the home.ts re-export, so not listed).
const ALLOWLIST = ["framework/index.ts", "e2e.ts", "notices.ts", "rsiProgress.ts"];
const MODULE_RE = /\.(?:tsx?|css)$/;
const EXTENSIONS = ["", ".ts", ".tsx", ".css", "/index.ts", "/index.tsx"];

function parseArgs(argv) {
  const args = { enforce: false, json: false, root: resolve(dirname(fileURLToPath(import.meta.url)), "../..") };
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--enforce") args.enforce = true;
    else if (argv[i] === "--json") args.json = true;
    else if (argv[i] === "--root" && argv[i + 1]) args.root = resolve(argv[++i]);
    else throw new Error(`unknown argument: ${argv[i]}`);
  }
  return args;
}

function walk(dir, out = []) {
  if (!existsSync(dir)) return out;
  for (const ent of readdirSync(dir, { withFileTypes: true })) {
    const p = join(dir, ent.name);
    if (ent.isDirectory()) walk(p, out);
    else out.push(p);
  }
  return out;
}

const isModule = (f) => MODULE_RE.test(f) && !f.endsWith(".d.ts");
const posix = (p) => p.split(sep).join("/");

function resolveSpecifier(fromFile, spec, web) {
  if (!spec.startsWith(".") && !spec.startsWith("/")) return null; // bare package
  const base = spec.startsWith("/") ? join(web, spec) : resolve(dirname(fromFile), spec);
  for (const ext of EXTENSIONS) {
    const cand = base + ext;
    if (existsSync(cand) && statSync(cand).isFile()) return cand;
  }
  return null;
}

function edges(file, web) {
  const text = readFileSync(file, "utf8");
  const specs = file.endsWith(".css")
    ? [...text.matchAll(/@import\s+(?:url\()?["']([^"']+)["']/g)].map((m) => m[1])
    : ts.preProcessFile(text, true, true).importedFiles.map((f) => f.fileName);
  return specs.map((s) => resolveSpecifier(file, s, web)).filter(Boolean);
}

function reachable(web) {
  const html = join(web, "index.html");
  const roots = [join(web, "src/main.tsx")];
  if (existsSync(html)) {
    for (const m of readFileSync(html, "utf8").matchAll(/<(?:script|link)[^>]+(?:src|href)="([^"]+\.(?:tsx?|css))"/g)) {
      roots.push(join(web, m[1]));
    }
  }
  const seen = new Set();
  const stack = roots.filter(existsSync);
  while (stack.length) {
    const f = stack.pop();
    if (seen.has(f)) continue;
    seen.add(f);
    stack.push(...edges(f, web));
  }
  return seen;
}

function checkOrphans(web, src, srcFiles, findings) {
  const live = reachable(web);
  const allow = new Set(ALLOWLIST.map((f) => join(src, f)));
  const orphans = [];
  for (const f of srcFiles) {
    if (live.has(f) || allow.has(f)) continue;
    orphans.push(posix(relative(web, f)));
    findings.push({ rule: "web-orphan-file", file: posix(relative(web, f)), line: 0, detail: "unreachable from src/main.tsx" });
  }
  for (const f of allow) {
    const why = !existsSync(f) ? "allowlisted file missing" : live.has(f) ? "allowlisted file is now reachable" : null;
    if (why) findings.push({ rule: "web-allowlist-stale", file: posix(relative(web, f)), line: 0, detail: why });
  }
  return orphans;
}

const EXPORTABLE = (n) => ts.isFunctionDeclaration(n) || ts.isClassDeclaration(n) || ts.isInterfaceDeclaration(n)
  || ts.isTypeAliasDeclaration(n) || ts.isEnumDeclaration(n) || ts.isVariableStatement(n);

function exportedNames(sf) {
  const out = [];
  for (const node of sf.statements) {
    if (!EXPORTABLE(node)) continue;
    const mods = ts.canHaveModifiers(node) ? ts.getModifiers(node) ?? [] : [];
    if (!mods.some((m) => m.kind === ts.SyntaxKind.ExportKeyword)) continue;
    if (mods.some((m) => m.kind === ts.SyntaxKind.DefaultKeyword || m.kind === ts.SyntaxKind.DeclareKeyword)) continue;
    const kind = ts.SyntaxKind[node.kind].replace(/Declaration|Statement/, "").toLowerCase();
    const names = ts.isVariableStatement(node) ? node.declarationList.declarations.map((d) => d.name) : [node.name];
    for (const id of names) if (id && ts.isIdentifier(id)) out.push({ name: id.text, pos: id.getStart(sf), kind });
  }
  return out;
}

function checkDeadExports(web, src, srcFiles, findings) {
  const cfgPath = join(web, "tsconfig.json");
  const cfg = ts.readConfigFile(cfgPath, ts.sys.readFile);
  if (cfg.error) throw new Error(`cannot read ${cfgPath}`);
  const parsed = ts.parseJsonConfigFileContent(cfg.config, ts.sys, web);
  const tests = walk(join(web, "test")).filter((f) => f.endsWith(".ts") && !f.endsWith(".d.ts"));
  const rootNames = [...new Set([...parsed.fileNames.map((f) => resolve(f)), ...tests])];
  const options = { ...parsed.options, noEmit: true, noUnusedLocals: false, noUnusedParameters: false };
  const host = {
    getScriptFileNames: () => rootNames,
    getScriptVersion: () => "0",
    getScriptSnapshot: (f) => {
      const t = ts.sys.readFile(f);
      return t === undefined ? undefined : ts.ScriptSnapshot.fromString(t);
    },
    getCurrentDirectory: () => web,
    getCompilationSettings: () => options,
    getDefaultLibFileName: (o) => ts.getDefaultLibFilePath(o),
    fileExists: ts.sys.fileExists,
    readFile: ts.sys.readFile,
    readDirectory: ts.sys.readDirectory,
    directoryExists: ts.sys.directoryExists,
    getDirectories: ts.sys.getDirectories,
    realpath: ts.sys.realpath,
  };
  const ls = ts.createLanguageService(host, ts.createDocumentRegistry());
  const program = ls.getProgram();
  const dead = [];
  let scanned = 0;
  for (const f of srcFiles) {
    const sf = f.endsWith(".css") ? undefined : program.getSourceFile(f);
    if (!sf) continue;
    for (const ex of exportedNames(sf)) {
      scanned++;
      const refs = ls.findReferences(f, ex.pos) ?? [];
      const total = refs.reduce((n, r) => n + r.references.length, 0);
      if (total > 1) continue;
      const line = sf.getLineAndCharacterOfPosition(ex.pos).line + 1;
      const file = posix(relative(web, f));
      dead.push({ file, line, name: ex.name, kind: ex.kind });
      findings.push({ rule: "web-dead-export", file, line, detail: `${ex.kind} ${ex.name} has no references` });
    }
  }
  return { dead, scanned };
}

function main() {
  let args;
  try { args = parseArgs(process.argv.slice(2)); } catch (err) { console.error(String(err.message)); return 2; }
  const web = join(args.root, "web");
  const src = join(web, "src");
  if (!existsSync(join(src, "main.tsx"))) {
    console.error(`checkDeadExports: missing ${join(src, "main.tsx")}`);
    return 2;
  }
  const srcFiles = walk(src).filter(isModule).sort();
  const findings = [];
  const orphanFiles = checkOrphans(web, src, srcFiles, findings);
  const { dead, scanned } = checkDeadExports(web, src, srcFiles, findings);
  const res = { ok: findings.length === 0, filesScanned: srcFiles.length, exportsScanned: scanned, deadExports: dead, orphanFiles, findings };
  if (args.json) console.log(JSON.stringify(res, null, 2));
  else {
    console.log(`web dead-exports: files=${res.filesScanned} exports=${scanned} deadExports=${dead.length} orphanFiles=${orphanFiles.length} blocking=${findings.length}`);
    for (const f of findings) console.log(`  FAIL web/${f.file}:${f.line} [${f.rule}] ${f.detail}`);
  }
  return args.enforce && !res.ok ? 1 : 0;
}

process.exitCode = main();

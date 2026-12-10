// The web dead-export and orphan-file gate: web/scripts/checkDeadExports.mjs.
// The real tree must stay clean; a tiny temp fixture proves each rule fires.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const SCRIPT = fileURLToPath(new URL("../scripts/checkDeadExports.mjs", import.meta.url));
const REPO = fileURLToPath(new URL("../..", import.meta.url));

function run(root: string) {
  const res = spawnSync(process.execPath, [SCRIPT, "--json", "--enforce", "--root", root], { encoding: "utf8" });
  return { status: res.status, report: JSON.parse(res.stdout) };
}

function write(root: string, rel: string, text: string) {
  const file = join(root, "web", rel);
  mkdirSync(dirname(file), { recursive: true });
  writeFileSync(file, text);
}

function fixture(): string {
  const root = mkdtempSync(join(tmpdir(), "dead-exports-"));
  write(root, "tsconfig.json", JSON.stringify({
    compilerOptions: { strict: true, module: "ESNext", moduleResolution: "bundler", allowImportingTsExtensions: true, noEmit: true },
    include: ["src"],
  }));
  write(root, "src/main.tsx", 'import { used } from "./lib.ts";\nimport "./index.css";\nconsole.log(used(), import("./lazy.ts"));\n');
  write(root, "src/index.css", '@import "./styles/tokens.css";\n');
  write(root, "src/styles/tokens.css", ":root {}\n");
  write(root, "src/lazy.ts", "export const lazyValue = 1;\n");
  write(root, "src/lib.ts", "export function used(): number {\n  return 1;\n}\n");
  write(root, "test/lazy.test.ts", 'import { lazyValue } from "../src/lazy.ts";\nconsole.log(lazyValue);\n');
  for (const f of ["framework/index.ts", "e2e.ts", "notices.ts", "rsiProgress.ts"]) write(root, `src/${f}`, "export {};\n");
  return root;
}

test("the real web tree has no dead exports or orphan files", () => {
  const { status, report } = run(REPO);
  assert.equal(status, 0, JSON.stringify(report.findings));
  assert.equal(report.ok, true);
  assert.deepEqual(report.deadExports, []);
  assert.deepEqual(report.orphanFiles, []);
});

test("a clean fixture passes; an injected dead export and orphan file fail", () => {
  const root = fixture();
  try {
    assert.equal(run(root).status, 0);
    write(root, "src/lib.ts", "export function used(): number {\n  return 1;\n}\nexport type Dead = string;\n");
    write(root, "src/orphan.ts", "export const lonely = 1;\nconsole.log(lonely);\n");
    const { status, report } = run(root);
    assert.equal(status, 1);
    assert.deepEqual(report.deadExports.map((d: { name: string }) => d.name), ["Dead"]);
    assert.deepEqual(report.orphanFiles, ["src/orphan.ts"]);
    const rules = new Set(report.findings.map((f: { rule: string }) => f.rule));
    assert.deepEqual([...rules].sort(), ["web-dead-export", "web-orphan-file"]);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("a stale allowlist entry fails", () => {
  const root = fixture();
  try {
    rmSync(join(root, "web/src/notices.ts"));
    const { status, report } = run(root);
    assert.equal(status, 1);
    assert.deepEqual(report.findings.map((f: { rule: string; file: string }) => `${f.rule}:${f.file}`), ["web-allowlist-stale:src/notices.ts"]);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

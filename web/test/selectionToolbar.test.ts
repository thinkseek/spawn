// The Side Chat selection pill's placement (SelectionToolbar.tsx). node
// strips types by itself but knows no JSX, so the `.tsx` is transpiled by the
// TypeScript web/ already depends on, as in agentsConsoleRendered.test.ts.

import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import ts from "typescript";

const SRC = new URL("../src/", import.meta.url).href;

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier.startsWith(".") && context.parentURL?.startsWith(SRC) && !/\.[cm]?[jt]sx?$/.test(specifier)) {
      for (const suffix of [".ts", ".tsx"]) {
        const url = new URL(specifier + suffix, context.parentURL);
        if (existsSync(url)) return { url: url.href, shortCircuit: true };
      }
    }
    return nextResolve(specifier, context);
  },
  load(url, context, nextLoad) {
    if (!url.startsWith(SRC) || !url.endsWith(".tsx")) return nextLoad(url, context);
    const { outputText } = ts.transpileModule(readFileSync(new URL(url), "utf8"), {
      fileName: fileURLToPath(url),
      compilerOptions: { jsx: ts.JsxEmit.ReactJSX, module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2022 },
    });
    return { format: "module", source: outputText, shortCircuit: true };
  },
});

const { selectionPillAt, SelectionToolbar } = await import("../src/components/trace/SelectionToolbar.tsx");

test("the pill sits centred above the selection", () => {
  assert.deepEqual(selectionPillAt({ top: 300, bottom: 320, left: 400, width: 200 }, 1280), { top: 292, left: 500, below: false });
});

test("the pill flips below a selection at the top edge", () => {
  assert.deepEqual(selectionPillAt({ top: 20, bottom: 40, left: 400, width: 100 }, 1280), { top: 48, left: 450, below: true });
});

test("the pill stays on screen at both side edges, even on a narrow phone", () => {
  assert.equal(selectionPillAt({ top: 300, bottom: 320, left: 0, width: 10 }, 1280).left, 120);
  assert.equal(selectionPillAt({ top: 300, bottom: 320, left: 1250, width: 20 }, 1280).left, 1160);
  assert.equal(selectionPillAt({ top: 300, bottom: 320, left: 300, width: 40 }, 200).left, 120);
});

test("the toolbar is a component", () => {
  assert.equal(typeof SelectionToolbar, "function");
});

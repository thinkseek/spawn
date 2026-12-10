// Importing this module makes the web/src `.tsx` graph loadable under
// `node --test`: node strips types by itself but knows no JSX, and src uses
// bundler-style extensionless relative imports. Import it before the first
// dynamic import of a src module that reaches a `.tsx` file.

import { existsSync, readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { fileURLToPath } from "node:url";

import ts from "typescript";

const SRC = new URL("../../src/", import.meta.url).href;

registerHooks({
  // The bundler's rule for `import "./x"` under src: the file may be x.ts or x.tsx.
  resolve(specifier, context, nextResolve) {
    if (
      specifier.startsWith(".") &&
      context.parentURL?.startsWith(SRC) &&
      !/\.[cm]?[jt]sx?$/.test(specifier)
    ) {
      for (const suffix of [".ts", ".tsx"]) {
        const url = new URL(specifier + suffix, context.parentURL);
        if (existsSync(url)) return { url: url.href, shortCircuit: true };
      }
    }
    return nextResolve(specifier, context);
  },
  // Transpile src `.tsx` (a `?query` suffix allowed) with the automatic JSX runtime.
  load(url, context, nextLoad) {
    const path = url.split("?")[0];
    if (!url.startsWith(SRC) || !path.endsWith(".tsx")) return nextLoad(url, context);
    const { outputText } = ts.transpileModule(readFileSync(new URL(path), "utf8"), {
      fileName: fileURLToPath(url),
      compilerOptions: {
        jsx: ts.JsxEmit.ReactJSX,
        module: ts.ModuleKind.ESNext,
        target: ts.ScriptTarget.ES2022,
      },
    });
    return { format: "module", source: outputText, shortCircuit: true };
  },
});

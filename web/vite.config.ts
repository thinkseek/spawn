import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig, type Plugin } from "vite";

// Every build checks the theme's text/background pairs against WCAG AA
// (scripts/contrast.mjs) before anything is bundled, and fails on a pair
// below its minimum, so `npm run build` and the gate's check-web refuse a
// palette that is hard to read. A plugin rather than a package.json script:
// package.json is the dependency set check-web guards.
function contrast(): Plugin {
  return {
    name: "spawn-contrast",
    apply: "build",
    buildStart() {
      const script = fileURLToPath(new URL("./scripts/contrast.mjs", import.meta.url));
      try {
        execFileSync(process.execPath, [script], { encoding: "utf8" });
      } catch (e) {
        const report = String((e as { stdout?: string }).stdout ?? (e as Error).message);
        const failing = report.split("\n").filter((l) => /^\s+(FAIL|\?)|below their minimum/.test(l));
        throw new Error(`theme contrast check failed (node scripts/contrast.mjs):\n${failing.join("\n")}`);
      }
    },
  };
}

// Emit the single-source PWA assets (`web/src/pwa/*`) into `web/dist/`
// during build so external static servers (e.g. `spawn-node front --serve edge`)
// can serve them alongside the UI bundle without duplicating source files.
const PWA_ASSETS = ["sw.js", "manifest.webmanifest", "icon.svg"] as const;

// The commit this bundle is built from, baked into the client so the feature
// map can compare it with the backend's `server_build_head` and prompt a PWA
// update when a new backend meets a stale cached shell. `SPAWN_BUILD_HEAD`
// wins (release builds pass the pinned commit); otherwise ask git; a source
// tarball without .git yields "" (the mismatch gate then stays inert).
function resolveBuildHead(): string {
  const fromEnv = process.env.SPAWN_BUILD_HEAD?.trim();
  if (fromEnv) return fromEnv;
  try {
    return execFileSync("git", ["rev-parse", "HEAD"], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
    }).trim();
  } catch {
    return "";
  }
}

const SPAWN_BUILD_HEAD = resolveBuildHead();

function pwaAssets(): Plugin {
  return {
    name: "spawn-pwa-assets",
    apply: "build",
    generateBundle() {
      for (const fileName of PWA_ASSETS) {
        const source = readFileSync(new URL(`./src/pwa/${fileName}`, import.meta.url), "utf8");
        this.emitFile({ type: "asset", fileName, source });
      }
    },
  };
}

export default defineConfig({
  // Replaced at bundle time with the build commit (see resolveBuildHead);
  // web/src/buildHead.ts reads it through the global declaration.
  define: {
    __SPAWN_BUILD_HEAD__: JSON.stringify(SPAWN_BUILD_HEAD),
  },
  plugins: [contrast(), pwaAssets(), react(), tailwindcss()],
  build: {
    rolldownOptions: {
      output: {
        codeSplitting: {
          groups: [
            {
              name: "vendor-react",
              test: /node_modules[\\/](?:react|react-dom|scheduler)[\\/]/,
              priority: 30,
            },
            {
              name: "vendor-motion",
              test: /node_modules[\\/](?:motion|framer-motion)[\\/]/,
              priority: 30,
            },
            { name: "vendor-d3", test: /node_modules[\\/]d3-/, priority: 30 },
            // @xterm/xterm is dynamically imported by xtermLoader.ts only, so
            // this group is an async chunk never loaded by the entry.
            { name: "vendor-xterm", test: /node_modules[\\/]@xterm[\\/]/, priority: 30 },
            // Collapse remaining static entry dependencies (preload helper, shared
            // app core, and initial shell icons) into the eager app bundle so cold
            // index.html loads <= 5 files instead of 15 tiny micro-chunks.
            { name: "app-core", tags: ["$initial"], priority: 20 },
            // Group lazy-only lucide-react icons into one compact async chunk so
            // lazy routes never fan out into 20+ 200-byte icon micro-requests.
            { name: "vendor-icons-lazy", test: /node_modules[\\/]lucide-react[\\/]/, priority: 10 },
          ],
        },
      },
    },
  },
  // Inline, so vite never loads a postcss.config.js or .postcssrc from the
  // tree (deploy.sh builds the UI with `--config vite.config.ts`, so no
  // vite.config.js is loaded either). Tailwind runs as the plugin above.
  css: { postcss: {} },
});

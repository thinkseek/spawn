// SSR + source-contract coverage for the native interactive upgrade of the
// standalone terminal route (`#/terminal/<address>`, StandaloneTerminalView).
//
// The Owner-visible regression this locks: the controllable `n199/tmux-p0`
// screen used to render a big gray disabled input carrying
// "实时查看模式下已锁定盲输；切到「快照模式」发送" while the xterm surface was
// `disableStdin: true`. After the native-interactive upgrade an operator
// opening a controllable terminal gets:
//   * a mode badge with data-attach-mode="interactive";
//   * the compact shared quick-key bar (Ctrl+C/Esc/Tab/↑/↓/Enter) whose
//     buttons call controllerRef.sendInput with the exact chord bytes;
//   * NO locked-blind-input copy in the rendered live tree.
// Viewers (and observe_only carriers) instead get the explicit read-only
// footer + data-attach-mode="observe".
//
// The file itself contains no JSX (Node strips types but knows no JSX):
// components are built with React.createElement and the same registerHooks
// prelude as webRenderSmoke.test.ts makes the src `.tsx` graph loadable.
// Run: `node --test test/standaloneTerminalView.test.ts` or `pnpm test`.

import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

process.env.NODE_ENV = "production";

const ts = (await import("typescript")).default;
const SRC = new URL("../src/", import.meta.url).href;

registerHooks({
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
  load(url, context, nextLoad) {
    if (!url.startsWith(SRC) || !url.endsWith(".tsx")) return nextLoad(url, context);
    const { outputText } = ts.transpileModule(readFileSync(new URL(url), "utf8"), {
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

// Minimal browser globals for render-phase initializers (storage shim +
// location). renderToStaticMarkup never runs effects, so no DOM/ResizeObserver
// is needed here; the viewport's xterm boot lives in an effect and is absent.
function installBrowserShim(): void {
  const storage = new Map<string, string>();
  const storageShim = {
    getItem(key: string): string | null {
      return storage.has(key) ? (storage.get(key) as string) : null;
    },
    setItem(key: string, value: string): void {
      storage.set(key, String(value));
    },
    removeItem(key: string): void {
      storage.delete(key);
    },
    clear(): void {
      storage.clear();
    },
    key(index: number): string | null {
      return Array.from(storage.keys())[index] ?? null;
    },
    get length(): number {
      return storage.size;
    },
  };
  const noop = (): void => {};
  const windowShim = {
    localStorage: storageShim,
    sessionStorage: storageShim,
    addEventListener: noop,
    removeEventListener: noop,
    location: {
      href: "http://console.test/#/terminal/n199%2Ftmux-p0",
      origin: "http://console.test",
      protocol: "http:",
      host: "console.test",
      hostname: "console.test",
      port: "",
      pathname: "/",
      search: "",
      hash: "#/terminal/n199%2Ftmux-p0",
    },
  };
  Object.defineProperty(globalThis, "window", { value: windowShim, configurable: true, writable: true });
  Object.defineProperty(globalThis, "localStorage", { value: storageShim, configurable: true, writable: true });
  Object.defineProperty(globalThis, "sessionStorage", { value: storageShim, configurable: true, writable: true });
}

installBrowserShim();

const ReactNamespace = await import("react");
const React = (ReactNamespace as { default?: typeof ReactNamespace }).default ?? ReactNamespace;
const { renderToStaticMarkup } = await import("react-dom/server");
const i18n = await import("../src/i18n.ts");
const { StandaloneTerminalView } = await import(
  "../src/components/agents/StandaloneTerminalView.tsx"
);

const noop = (): void => {};

function renderStandalone(role: { kind: "operator" } | { kind: "viewer"; expiresAtMs: number }): string {
  i18n.setLocale("zh");
  const element = React.createElement(
    StandaloneTerminalView as never,
    {
      address: "n199/tmux-p0",
      role,
      onSelectAddress: noop,
      onBackToConsole: noop,
    } as never,
  );
  return renderToStaticMarkup(element as Parameters<typeof renderToStaticMarkup>[0]);
}

// ---------------------------------------------------------------------------
// Rendered contract: operator + controllable tmux carrier -> native bar.
// ---------------------------------------------------------------------------

test("operator standalone render upgrades the controllable terminal to the native quick-key bar without header clutter", () => {
  const html = renderStandalone({ kind: "operator" });

  // Redundant "实时交互" badge is hidden in default interactive mode; live status dot shows instead.
  assert.ok(!html.includes('data-attach-mode="interactive"'), "default interactive mode omits redundant mode badge");
  assert.ok(!html.includes("实时交互"), "redundant 实时交互 badge text omitted");
  assert.match(html, /class="agent-observe-dot"[^>]*data-attach-dot=/, "compact live dot rendered in header");

  // Removed mode/width toggles & retry clutter are absent in connecting/live states.
  for (const removed of [">实时流<", ">重连<", "快照模式", "屏幕宽度模式", "切到快照", "原生交互", "Native interactive"]) {
    assert.ok(!html.includes(removed), `rendered HTML omits ${removed}`);
  }

  // The compact quick-key bar replaces the big locked composer.
  assert.match(html, /data-quick-key-bar=""/, "quick-key bar container rendered");
  for (const id of ["ctrl-c", "esc", "tab", "up", "down", "enter"]) {
    assert.match(
      html,
      new RegExp(`data-quick-key="${id}"`),
      `quick-key button ${id} rendered`,
    );
  }
  for (const label of ["Ctrl+C", "Esc", "Tab", "↑", "↓", "Enter"]) {
    assert.ok(html.includes(`>${label}<`), `quick-key cap ${label} rendered as button text`);
  }

  // The Owner-reported lock prompt and its disabled gray input are gone.
  assert.ok(
    !html.includes("实时查看模式下已锁定盲输"),
    "the locked blind-input copy must not render",
  );
  assert.ok(!/placeholder="[^"]*已锁定盲输/.test(html), "no disabled locked-input placeholder");
  assert.ok(!html.includes("data-readonly-footer"), "operator must not get the read-only footer");

  // The live xterm layer host is mounted (the viewport effect boots xterm in
  // a real browser; SSR only emits the host div).
  assert.match(html, /class="agent-observe-host"[^>]*data-xterm-host=""/, "xterm host div rendered");
});

test("viewer standalone render keeps the explicit read-only footer and observe badge", () => {
  const html = renderStandalone({ kind: "viewer", expiresAtMs: Date.now() + 3_600_000 });

  assert.match(html, /data-attach-mode="observe"/, "viewer badge must mark the session observe");
  assert.ok(html.includes("只读观察"), "read-only badge label (zh) rendered");
  assert.match(html, /data-readonly-footer=""/, "read-only footer rendered for viewers");
  assert.ok(
    html.includes("只读观察模式"),
    "read-only footer explains why input is unavailable",
  );
  assert.ok(!html.includes("data-quick-key-bar"), "viewers must not get the interactive quick-key bar");
  assert.ok(
    !html.includes("实时查看模式下已锁定盲输"),
    "the old lock prompt is replaced by the clear read-only footer",
  );
});

test("shared QuickKeyBar wires buttons to the controller input path; Standalone removes lock copy and unifies Send/Stop fallback", () => {
  const source = readFileSync(
    new URL("../src/components/agents/StandaloneTerminalView.tsx", import.meta.url),
    "utf8",
  );
  const barSource = readFileSync(
    new URL("../src/components/agents/QuickKeyBar.tsx", import.meta.url),
    "utf8",
  );

  // Each quick-key button writes its chord through the live controller WS.
  assert.ok(
    /onClick=\{\(\) => controllerRef\.current\?\.sendInput\(key\.data\)\}/.test(barSource),
    "QuickKeyBar onClick calls controllerRef.sendInput(key.data)",
  );
  assert.ok(!barSource.includes("原生交互"), "QuickKeyBar removes verbose desktop status text");
  // The bar is disabled unless the attach state is live (the `live` prop).
  assert.ok(/disabled=\{!live\}/.test(barSource), "quick-key buttons disable until live");
  for (const id of ["ctrl-c", "esc", "tab", "up", "down", "enter"]) {
    assert.ok(
      new RegExp(`id: "${id}"`).test(
        readFileSync(
          new URL("../src/components/agents/agentConsoleHelpers.ts", import.meta.url),
          "utf8",
        ),
      ),
      `shared QUICK_INPUT_KEYS defines ${id}`,
    );
  }
  // Standalone renders the shared bar with its live state and controller ref.
  assert.ok(
    /import \{ QuickKeyBar \} from "\.\/QuickKeyBar"/.test(source),
    "Standalone imports the shared QuickKeyBar",
  );
  assert.ok(
    /<QuickKeyBar[\s\S]*?live=\{interactiveLive\}[\s\S]*?controllerRef=\{attachControllerRef\}/.test(source),
    "the shared bar receives interactiveLive and the attach controller ref",
  );
  // The viewport receives the explicit role-derived mode + shared ref.
  assert.ok(
    /<AgentObserveViewport[\s\S]*?interactive=\{interactiveCapable\}[\s\S]*?controllerRef=\{attachControllerRef\}/.test(source),
    "viewport gets interactive flag and the shared controller ref",
  );
  // Legacy snapshot/width/lock controls are completely gone from StandaloneTerminalView.
  for (const removed of [
    "实时查看模式下已锁定盲输",
    "切到快照模式",
    "切到快照输入",
    "快照模式",
    "setObserveLive",
    "setWidthMode",
    "widthMode=",
  ]) {
    assert.ok(!source.includes(removed), `StandaloneTerminalView omits ${removed}`);
  }
  // Retry is gated strictly on fallback && canRetry.
  assert.match(
    source,
    /liveStreamAllowed && attachState\.kind === "fallback" && attachState\.canRetry/,
    "Retry button renders strictly on fallback && canRetry",
  );
  // Fallback form unifies Send/Stop state via data-composer-stop.
  assert.match(source, /data-composer-stop="true"/, "fallback bar unifies Stop button state");
});

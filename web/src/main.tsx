import { StrictMode } from "react";
import { createRoot } from "react-dom/client";

import App from "./App";
import { CLIENT_BUILD_HEAD } from "./buildHead.ts";
import { installChunkReloadGuard } from "./chunkReloadGuard.ts";
import "./index.css";

if (typeof document !== "undefined") {
  document.documentElement.dataset.spawnBuildHead = CLIENT_BUILD_HEAD;
}

installChunkReloadGuard();

function registerServiceWorker(): void {
  if (!import.meta.env.PROD || !("serviceWorker" in navigator) || !window.isSecureContext) return;
  const hadController = Boolean(navigator.serviceWorker.controller);
  let reloaded = false;
  navigator.serviceWorker.addEventListener("controllerchange", () => {
    if (!hadController || reloaded) return;
    reloaded = true;
    window.location.reload();
  });
  window.addEventListener("load", () => {
    navigator.serviceWorker
      .register("/sw.js", { scope: "/", updateViaCache: "none" })
      .then((registration) => {
        const update = () => void registration.update().catch(() => {});
        update();
        document.addEventListener("visibilitychange", () => {
          if (document.visibilityState === "visible") update();
        });
      })
      .catch((error: unknown) => {
        console.warn("spawn: the service worker was not registered", error);
      });
  });
}

registerServiceWorker();

function installUiTelemetry(): void {
  if (typeof window === "undefined" || !navigator.sendBeacon || !/^https:\/\/([a-z0-9-]+\.)?chenllm\.com$/i.test(location.origin)) return;
  let lcp: number | null = null, cls = 0, inp: number | null = null, fontMs: number | null = null, errs = 0, sent = false;
  const t0 = performance.now();
  const obs = (type: string, fn: (e: PerformanceEntry) => void, extra?: Record<string, unknown>) => {
    try { new PerformanceObserver((l) => l.getEntries().forEach(fn)).observe({ type, buffered: true, ...extra } as PerformanceObserverInit); } catch { /* ignore */ }
  };
  obs("largest-contentful-paint", (e) => { lcp = Math.round(e.startTime); });
  obs("layout-shift", (e) => { const s = e as PerformanceEntry & { hadRecentInput?: boolean; value?: number }; if (!s.hadRecentInput) cls += s.value || 0; });
  obs("event", (e) => { if (e.duration && (inp === null || e.duration > inp)) inp = Math.round(e.duration); }, { durationThreshold: 40 });
  let fontLoading = false;
  try {
    document.fonts?.addEventListener("loading", () => {
      fontLoading = true;
      document.fonts.ready.then(() => { fontMs = Math.round(performance.now()); }).catch(() => {});
    }, { once: true });
    document.fonts?.ready?.then(() => { if (!fontLoading && fontMs === null) fontMs = Math.round(performance.now()); }).catch(() => {});
  } catch { /* ignore */ }
  const bumpErr = () => { errs = Math.min(errs + 1, 100); };
  window.addEventListener("error", bumpErr);
  window.addEventListener("unhandledrejection", bumpErr);
  const flush = () => {
    if (sent) return;
    sent = true;
    const rawHash = location.hash.split("?")[0] ?? "";
    const route = ((location.pathname || "/") + (/^#\/[a-zA-Z0-9/_-]{0,48}$/.test(rawHash) ? rawHash : "")).slice(0, 64);
    const body = JSON.stringify({
      project: "spawn", route, viewport: window.innerWidth <= 720 ? "mobile" : "desktop",
      lcp_ms: Math.min(60000, Math.max(0, lcp ?? Math.round(performance.now() - t0))),
      cls_x1000: Math.min(10000, Math.round(cls * 1000)),
      inp_ms: inp !== null ? Math.min(60000, Math.max(0, inp)) : null,
      font_ms: fontMs !== null ? Math.min(30000, Math.max(0, fontMs)) : null, js_errors: errs,
    });
    try { navigator.sendBeacon("https://spawn.chenllm.com/api/ui-telemetry", new Blob([body], { type: "text/plain" })); } catch { /* ignore */ }
  };
  document.addEventListener("visibilitychange", () => { if (document.visibilityState === "hidden") flush(); });
  window.addEventListener("pagehide", flush);
  window.setTimeout(flush, 6000);
}

installUiTelemetry();

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <App />
  </StrictMode>,
);

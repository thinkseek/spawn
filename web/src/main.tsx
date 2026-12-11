import { StrictMode } from "react";
import { createRoot } from "react-dom/client";

import App from "./App";
import { CLIENT_BUILD_HEAD } from "./buildHead.ts";
import { installChunkReloadGuard } from "./chunkReloadGuard.ts";
import "./index.css";

// Expose the baked build commit for diagnostics and for the feature map's
// server_build_head comparison (the actual mismatch notice lives in
// FeatureMapView via buildHead.ts).
if (typeof document !== "undefined") {
  document.documentElement.dataset.spawnBuildHead = CLIENT_BUILD_HEAD;
}

// A rollout replaced a hashed chunk: reload onto the new build, once.
installChunkReloadGuard();

/** The PWA shell (`/sw.js`, embedded in `spawn serve`,
 * crates/spawn-cli/src/serve/pwa.rs): registered once the page has loaded,
 * in a build only (the dev server's modules are not hashed assets), and only
 * where service workers exist and the page is a secure context (https, or
 * localhost). A failure leaves the page as it is: online, uncached. */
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
        // Check for a new shell on every load (sw.js is served no-cache); the
        // feature map additionally forces an update when server_build_head
        // differs from this bundle's head.
        void registration.update().catch(() => {});
        document.addEventListener("visibilitychange", () => {
          if (document.visibilityState === "visible") {
            void registration.update().catch(() => {});
          }
        });
      })
      .catch((error: unknown) => {
        console.warn("spawn: the service worker was not registered", error);
      });
  });
}

registerServiceWorker();

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <App />
  </StrictMode>,
);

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

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <App />
  </StrictMode>,
);

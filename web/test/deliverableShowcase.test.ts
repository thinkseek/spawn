import assert from "node:assert/strict";
import test from "node:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";

import "./harness/tsxLoader.ts";
import type { Mission, MissionTask } from "../src/missions.ts";

test("Markdown renders GFM tables, safe deliverable images, and blocks unsafe URLs", async () => {
  const { Markdown, isSafeMediaUrl } = await import("../src/components/missions/Markdown.tsx");
  const md = [
    "# Verification",
    "",
    "| Metric | Before | After |",
    "| --- | --- | --- |",
    "| Pass | 90% | 100% |",
    "",
    "![Live UI screenshot](/api/deliverables/media/" + "a".repeat(64) + ")",
    "![Blocked](javascript:alert(1))",
    "![Local](http://localhost:8787/api/local.png)",
    "![Loopback](http://127.0.0.1:8787/api/loopback.png)",
    "![Evil host](http://localhost.evil.com/x.png)",
    "![Evil ip](http://127.0.0.1.evil.com/x.png)",
    "See [report](https://example.com/r), `inline_id`, and [bad](javascript:void(0)).",
    "",
    "```poetry",
    "空山新雨后，天气晚来秋。",
    "```",
    "",
    "```poetry-vertical",
    "明月松间照",
    "```",
  ].join("\n");
  const html = renderToStaticMarkup(createElement(Markdown, { source: md }));
  assert.match(html, /<table/);
  assert.match(html, /<th[ >]/);
  assert.match(html, /100%/);
  assert.match(html, /<img[^>]+src="\/api\/deliverables\/media\/a{64}"/);
  assert.doesNotMatch(html, /(?:href|src)="javascript:/);
  assert.match(html, /href="https:\/\/example\.com\/r"/);
  assert.match(html, /cjk:leading-\[1\.72\]/);
  assert.match(html, /max-w-\[65ch\]/);
  assert.match(html, /text-balance/);
  assert.match(html, /text-\[0\.875em\]/);
  assert.match(html, /prose-poetry/);
  assert.match(html, /prose-poetry-vertical/);
  assert.match(html, /opacity-45">，<\/span>/);
  assert.match(html, /src="http:\/\/localhost:8787\/api\/local\.png"/);
  assert.match(html, /src="http:\/\/127\.0\.0\.1:8787\/api\/loopback\.png"/);
  assert.doesNotMatch(html, /src="http:\/\/localhost\.evil\.com|src="http:\/\/127\.0\.0\.1\.evil\.com/);
  for (const bad of ["http://localhost.evil.com/x.png", "http://127.0.0.1.evil.com/x.png", "javascript:alert(1)"])
    assert.equal(isSafeMediaUrl(bad), false, bad);
});

test("DeliverableShowcase renders screenshot gallery and rich non-screenshot outcome cards", async () => {
  const { DeliverableShowcase, safeDeliverableMediaUrl } = await import("../src/components/missions/DeliverableShowcase.tsx");
  const mission = { id: 7, text: "PA", state: "active", tasks: [] } as unknown as Mission;
  const task = {
    id: 1701,
    state: "landed",
    label: "Hybrid Compute Medium UI",
    candidate: "4cec6627cfe006d58d1fa2c6cae1ef90fa39c07c",
    metric: "+18% throughput",
    report: "Delivered warm-light web console and verified mobile client parity.",
  } as unknown as MissionTask;
  const html = renderToStaticMarkup(
    createElement(DeliverableShowcase, {
      mission,
      deliverables: [{ task, verify: false }],
      media: [
        {
          sha256: "b".repeat(64),
          mission_id: 7,
          task_id: 1701,
          kind: "screenshot",
          title: "PA Console Screenshot",
          caption: "Warm light view",
          rel_path: "docs/assets/pa-ui.png",
          mime: "image/png",
          size_bytes: 12345,
          created_at_ms: 1797700000000,
          url: "/api/deliverables/media/" + "b".repeat(64),
        },
      ],
    }),
  );
  assert.match(html, /PA Console Screenshot/);
  assert.match(html, /Hybrid Compute Medium UI/);
  assert.match(html, /\+18% throughput/);
  assert.match(html, /4cec662/);
  for (const [url, ok] of [["/api/deliverables/media/abc", true], ["https://cdn.example/x.png", true], ["http://127.0.0.1:8787/x", true], ["javascript:alert(1)", false], ["//evil.example/x.png", false], ["/api/deliverables/../secret", false], ["/api/deliverables/%2e%2e/%2e%2e/api/secret", false], ["/api/deliverables/%2E%2e/secret", false], ["/api/deliverables/media/a%2f%2e%2e/b", false], ["/api/deliverables/\t/x", false], ["/api/deliverables/\n/x", false], ["/api/deliverables/\r/x", false], ["/api/deliverables\\x", false], ["https://cdn.example/a\tb.png", false]] as const)
    assert.equal(safeDeliverableMediaUrl(url) !== null, ok, url);
  const media = (url: string) => ({ sha256: "c".repeat(64), mission_id: 7, task_id: 1701, kind: "screenshot", title: "Shot", caption: "", rel_path: "x.png", mime: "image/png", size_bytes: 1, created_at_ms: 0, url });
  const mixed = renderToStaticMarkup(createElement(DeliverableShowcase, {
    mission, deliverables: [],
    media: [media("javascript:alert(1)"), media("//evil.example/x.png"), media("https://cdn.example/ok.png")],
  }));
  assert.doesNotMatch(mixed, /javascript:|evil\.example/);
  assert.match(mixed, /https:\/\/cdn\.example\/ok\.png/);
});


test("useDeliverableMedia reloads after auth epoch advance and ignores stale responses", async (t) => {
  const { installMiniDom, MiniElement, miniSettle } = await import("./harness/miniDom.ts");
  const win = installMiniDom();
  for (const name of ["HTMLElement", "Element", "Node"]) Object.defineProperty(globalThis, name, { value: MiniElement, configurable: true, writable: true });
  Object.assign(MiniElement.prototype, { getBoundingClientRect: () => ({ width: 800, height: 600, top: 0, left: 0, right: 800, bottom: 600 }), scrollIntoView: () => {}, focus: () => {} });
  Object.assign(win, { matchMedia: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }) });
  const [{ createElement: h }, { createRoot }, { useDeliverableMedia }, api] = await Promise.all([
    import("react"), import("react-dom/client"), import("../src/components/missions/DeliverableShowcase.tsx"), import("../src/api.ts"),
  ]);
  let calls = 0;
  let releaseStale: ((r: Response) => void) | null = null;
  t.mock.method(globalThis, "fetch", async (input: string | URL | Request) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    if (!url.includes("/api/deliverables")) return Response.json({});
    calls += 1;
    if (calls === 1) return new Promise<Response>((resolve) => { releaseStale = resolve; });
    if (calls === 3) return new Promise<Response>(() => {});
    return Response.json({ items: [{ sha256: "d".repeat(64), mission_id: 7, task_id: null, kind: "screenshot", title: "Fresh Shot", caption: "", rel_path: "x.png", mime: "image/png", size_bytes: 1, created_at_ms: 0, url: "/api/deliverables/media/" + "d".repeat(64) }] });
  });
  const Probe = () => {
    const media = useDeliverableMedia(7, null);
    return h("div", null, media.map((m) => h("span", { key: m.sha256 }, m.title)));
  };
  const container = win.document.body.appendChild(win.document.createElement("div"));
  const root = createRoot(container as never);
  t.after(() => { root.unmount(); api.setServeToken(null); });
  root.render(h(Probe));
  await miniSettle();
  assert.equal(calls, 1);
  assert.ok(releaseStale);
  assert.equal(container.textContent, "");
  api.setServeToken("spw_test_deliverable");
  await miniSettle();
  assert.equal(calls, 2);
  assert.ok(container.textContent.includes("Fresh Shot"));
  releaseStale!(Response.json({ items: [{ sha256: "e".repeat(64), mission_id: 7, task_id: null, kind: "screenshot", title: "Stale Shot", caption: "", rel_path: "x.png", mime: "image/png", size_bytes: 1, created_at_ms: 0, url: "/api/deliverables/media/" + "e".repeat(64) }] }));
  await miniSettle();
  assert.ok(container.textContent.includes("Fresh Shot"));
  assert.equal(container.textContent.includes("Stale Shot"), false);
  api.setServeToken("spw_test_deliverable_2");
  await miniSettle();
  assert.equal(calls, 3);
  assert.equal(container.textContent.includes("Fresh Shot"), false, "auth epoch advance clears stale items immediately");
});

test("DeliverableShowcase clears stale media and lightbox on scope change", async (t) => {
  const { installMiniDom, MiniElement, miniFire, miniSettle } = await import("./harness/miniDom.ts");
  const win = installMiniDom();
  for (const name of ["HTMLElement", "Element", "Node"]) Object.defineProperty(globalThis, name, { value: MiniElement, configurable: true, writable: true });
  Object.assign(MiniElement.prototype, { getBoundingClientRect: () => ({ width: 800, height: 600, top: 0, left: 0, right: 800, bottom: 600 }), scrollIntoView: () => {}, focus: () => {} });
  Object.assign(win, { matchMedia: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }) });
  const [{ createElement: h }, { createRoot }, { DeliverableShowcase, useDeliverableMedia }] = await Promise.all([
    import("react"), import("react-dom/client"), import("../src/components/missions/DeliverableShowcase.tsx"),
  ]);
  t.mock.method(globalThis, "fetch", async (input: string | URL | Request) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    if (!url.includes("/api/deliverables")) return Response.json({});
    if (url.includes("mission=7")) return Response.json({ items: [{ sha256: "f".repeat(64), mission_id: 7, task_id: null, kind: "screenshot", title: "Old Shot", caption: "", rel_path: "x.png", mime: "image/png", size_bytes: 1, created_at_ms: 0, url: "/api/deliverables/media/" + "f".repeat(64) }] });
    return new Promise<Response>(() => {});
  });
  const Probe = ({ mission }: { mission: number }) => {
    const media = useDeliverableMedia(mission, null);
    const m = { id: mission, text: "M", state: "active", tasks: [] } as unknown as Mission;
    return h(DeliverableShowcase, { mission: m, deliverables: [], media });
  };
  const container = win.document.body.appendChild(win.document.createElement("div"));
  const root = createRoot(container as never);
  t.after(() => root.unmount());
  root.render(h(Probe, { mission: 7 }));
  await miniSettle();
  assert.ok(container.textContent.includes("Old Shot"));
  miniFire(container.find("thumbnail button", (el) => el.tagName === "BUTTON" && el.querySelector("img") !== null), "click");
  await miniSettle();
  assert.ok(container.querySelector('[role="dialog"]'));
  root.render(h(Probe, { mission: 8 }));
  await miniSettle();
  assert.equal(container.textContent.includes("Old Shot"), false);
  assert.equal(container.querySelector('[role="dialog"]'), null, "lightbox closes when media no longer contains active sha256");
});

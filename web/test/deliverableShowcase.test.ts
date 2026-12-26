import assert from "node:assert/strict";
import test from "node:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";

import "./harness/tsxLoader.ts";
import type { Mission, MissionTask } from "../src/missions.ts";

test("Markdown renders GFM tables, safe deliverable images, and blocks unsafe URLs", async () => {
  const { Markdown } = await import("../src/components/missions/Markdown.tsx");
  const md = [
    "# Verification",
    "",
    "| Metric | Before | After |",
    "| --- | --- | --- |",
    "| Pass | 90% | 100% |",
    "",
    "![Live UI screenshot](/api/deliverables/media/" + "a".repeat(64) + ")",
    "![Blocked](javascript:alert(1))",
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
});

test("DeliverableShowcase renders screenshot gallery and rich non-screenshot outcome cards", async () => {
  const { DeliverableShowcase } = await import("../src/components/missions/DeliverableShowcase.tsx");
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
});

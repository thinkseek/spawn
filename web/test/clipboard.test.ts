// copyText: the clipboard API when there is one, else (plain http) the
// copy command through a hidden textarea. A fake DOM stands in for the page.
//
// Run: `node --test web/test/clipboard.test.ts` (Node 22 type stripping).

import assert from "node:assert/strict";
import { test } from "node:test";

import { copyText } from "../src/clipboard.ts";

type Area = { value: string; style: Record<string, string>; removed: boolean };

function fakePage(execResult: boolean | "throw") {
  const areas: Area[] = [];
  const focused: string[] = [];
  const active = { focus: () => focused.push("terminal") };
  const document = {
    activeElement: active,
    body: { appendChild: (area: Area) => areas.push(area) },
    createElement: (): Area & Record<string, unknown> => {
      const area: Area & Record<string, unknown> = { value: "", style: {}, removed: false };
      area.setAttribute = () => undefined;
      area.select = () => undefined;
      area.remove = () => {
        area.removed = true;
      };
      return area;
    },
    execCommand: (command: string) => {
      assert.equal(command, "copy");
      if (execResult === "throw") throw new Error("denied");
      return execResult;
    },
  };
  return { document, areas, focused };
}

function install(navigator: unknown, document: unknown) {
  Object.defineProperty(globalThis, "navigator", { value: navigator, configurable: true });
  Object.defineProperty(globalThis, "document", { value: document, configurable: true });
}

test("the clipboard API is used when it exists", async () => {
  const written: string[] = [];
  const page = fakePage(false);
  install({ clipboard: { writeText: async (text: string) => void written.push(text) } }, page.document);
  assert.equal(await copyText("spawn ok"), true);
  assert.deepEqual(written, ["spawn ok"]);
  assert.equal(page.areas.length, 0);
});

test("plain http: no clipboard API, the copy command copies and focus returns", async () => {
  const page = fakePage(true);
  install({}, page.document);
  assert.equal(await copyText("spawn judge"), true);
  assert.equal(page.areas[0].value, "spawn judge");
  assert.equal(page.areas[0].removed, true);
  assert.deepEqual(page.focused, ["terminal"]);
});

test("a refused clipboard API falls back; a failed copy command says false", async () => {
  const page = fakePage("throw");
  install({ clipboard: { writeText: async () => Promise.reject(new Error("no focus")) } }, page.document);
  assert.equal(await copyText("x"), false);
  assert.equal(page.areas[0].removed, true);
});

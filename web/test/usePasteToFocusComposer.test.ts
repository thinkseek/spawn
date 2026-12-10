import assert from "node:assert/strict";
import { test } from "node:test";

import { KEY_OWNER_SELECTOR, keyOwnedBy } from "../src/hooks/usePasteToFocusComposer.ts";

/** An element stub whose ancestors match the given selector parts. */
function element(...owners: string[]): Element {
  return {
    closest(selector: string) {
      const parts = selector.split(",").map((part) => part.trim());
      return owners.some((owner) => parts.includes(owner)) ? this : null;
    },
  } as unknown as Element;
}

test("text fields, terminals, dialogs, the side chat and the palette keep their own paste", () => {
  for (const owner of [
    "input",
    "textarea",
    "select",
    '[contenteditable]:not([contenteditable="false"])',
    ".xterm",
    '[role="dialog"]',
    "[data-side-chat]",
    "[data-command-palette]",
  ]) {
    assert.ok(KEY_OWNER_SELECTOR.split(",").map((part) => part.trim()).includes(owner), owner);
    assert.equal(keyOwnedBy(element(owner)), true, owner);
  }
});

test("a stray paste on the page body or a turn card goes to the composer", () => {
  assert.equal(keyOwnedBy(null), false);
  assert.equal(keyOwnedBy(element()), false);
  assert.equal(keyOwnedBy(element("[data-turn-id]")), false);
});

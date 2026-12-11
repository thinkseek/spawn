import assert from "node:assert/strict";
import { test } from "node:test";

import {
  INTERRUPT_EXPIRY_MS,
  MASTER_MODES,
  MODE_TEXT,
  modeText,
  expired,
  isMode,
  masterBody,
  masterVerdict,
} from "../src/master.ts";
import type { MasterContext } from "../src/masterContext.ts";
import {
  formatMasterContextChip,
  openMasterWithContext,
  subscribeMasterContext,
} from "../src/masterContext.ts";

test("the four modes, each explained", () => {
  assert.deepEqual(MASTER_MODES, ["auto", "steer", "queue", "restart"]);
  for (const mode of MASTER_MODES) {
    for (const locale of ["zh", "en"] as const) {
      assert.ok(MODE_TEXT[mode][locale].label.length > 0);
      assert.ok(MODE_TEXT[mode][locale].hint.length > 0);
    }
  }
  // Localized labels, never the raw wire value.
  assert.deepEqual(
    MASTER_MODES.map((mode) => modeText(mode, "zh").label),
    ["智能", "插话", "排队", "重启"],
  );
  assert.deepEqual(
    MASTER_MODES.map((mode) => modeText(mode, "en").label),
    ["Auto", "Interrupt", "Queue", "Restart"],
  );
  assert.ok(isMode("steer"));
  assert.ok(!isMode("STEER"));
  assert.ok(!isMode(null));
  assert.deepEqual(masterBody("hi", "queue", "k"), { text: "hi", mode: "queue", key: "k" });
  // A page anchor goes with the message it was opened for, and only then.
  const context: MasterContext = { kind: "mission", id: 7, title: "Wave A1" };
  assert.deepEqual(masterBody("hi", "queue", "k", context), {
    text: "hi",
    mode: "queue",
    key: "k",
    context,
  });
  assert.equal("context" in masterBody("hi", "queue", "k"), false);
});

test("the page anchor is one chip, in the page's two locales", () => {
  assert.equal(
    formatMasterContextChip({ kind: "feature", id: "cap-web-dashboard", title: "Dashboard" }),
    "Feature · cap-web-dashboard · Dashboard",
  );
  assert.equal(
    formatMasterContextChip(
      { kind: "feature", id: "cap-web-dashboard", title: "Dashboard" },
      "zh",
    ),
    "功能 · cap-web-dashboard · Dashboard",
  );
  assert.equal(formatMasterContextChip({ kind: "mission", id: 7 }), "Mission #7");
  assert.equal(
    formatMasterContextChip({ kind: "friction", bucket: "handoff_schema_reject" }),
    "Friction · handoff_schema_reject",
  );
  assert.equal(
    formatMasterContextChip({ kind: "alert", id: "source_main_red", severity: "warning" }),
    "Alert · source_main_red · warning",
  );
  assert.equal(
    formatMasterContextChip({ kind: "mission", id: 7 }, "zh"),
    "任务 #7",
  );
});

test("the drawer opens on a context event and without a window it is a no-op", () => {
  type Listener = (event: { detail?: MasterContext }) => void;
  const listeners = new Set<Listener>();
  const globals = globalThis as { window?: unknown };
  const saved = globals.window;
  const windowShim = {
    addEventListener(_type: string, listener: Listener): void {
      listeners.add(listener);
    },
    removeEventListener(_type: string, listener: Listener): void {
      listeners.delete(listener);
    },
    dispatchEvent(event: { detail?: MasterContext }): boolean {
      for (const listener of listeners) listener(event);
      return true;
    },
  };
  globals.window = windowShim;
  try {
    const seen: Array<MasterContext | undefined> = [];
    const off = subscribeMasterContext((context) => seen.push(context));
    const context: MasterContext = { kind: "alert", id: "source_main_red" };
    openMasterWithContext(context);
    openMasterWithContext();
    assert.deepEqual(seen, [context, undefined]);
    off();
    openMasterWithContext(context);
    assert.equal(seen.length, 2, "unsubscribed");
  } finally {
    if (saved === undefined) delete globals.window;
    else globals.window = saved;
  }
  // No window at all: neither helper throws.
  assert.doesNotThrow(() => openMasterWithContext({ kind: "mission", id: 1 }));
  assert.doesNotThrow(() => subscribeMasterContext(() => undefined)());
});

test("a message's answer: sent (first time or replayed), kept for a retry, or refused for good", () => {
  assert.deepEqual(masterVerdict(202, { command_id: 9, woke: true, replayed: false }), {
    state: "sent",
    command_id: 9,
    woke: true,
    replayed: false,
  });
  assert.deepEqual(masterVerdict(202, { command_id: 9, replayed: true }), {
    state: "sent",
    command_id: 9,
    woke: false,
    replayed: true,
  });
  assert.equal(masterVerdict(null, null).state, "retry");
  assert.equal(masterVerdict(502, null).state, "retry");
  assert.equal(masterVerdict(429, null).state, "retry");
  assert.deepEqual(masterVerdict(409, { error: "the key was used" }), {
    state: "refused",
    error: "the key was used",
    status: 409,
  });
  assert.equal(masterVerdict(400, {}).state, "refused");
  assert.equal(masterVerdict(403, {}).state, "refused");
});

/** Review S2: sent only as the server says it, 202 with a numeric
 * command id; a bare 200 (a proxy's page) or a 202 without one stays in
 * the outbox, sent again with its key. */
test("a message is sent only on 202 with a command id", () => {
  for (const [status, body] of [
    [200, null],
    [200, { command_id: 9 }],
    [202, null],
    [202, { command_id: "9" }],
    [204, null],
  ] as const) {
    assert.equal(masterVerdict(status, body).state, "retry", `${status} ${JSON.stringify(body)}`);
  }
  assert.equal(masterVerdict(202, { command_id: 9 }).state, "sent");
});

test("a queued steer or restart expires after five minutes; auto and queue never do", () => {
  assert.equal(INTERRUPT_EXPIRY_MS, 300_000);
  for (const mode of ["steer", "restart"]) {
    assert.equal(expired(mode, 0, INTERRUPT_EXPIRY_MS), false, mode);
    assert.equal(expired(mode, 0, INTERRUPT_EXPIRY_MS + 1), true, mode);
  }
  for (const mode of ["auto", "queue"]) assert.equal(expired(mode, 0, 10 * INTERRUPT_EXPIRY_MS), false, mode);
});

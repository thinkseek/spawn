import assert from "node:assert/strict";
import { test } from "node:test";

import { MOVED_ROW_PRESS_DELAY_MS, OWN_INPUT_WINDOW_MS, createShiftGuard } from "../src/shiftGuard.ts";

type Listener = (event: FakeEvent) => void;

interface FakeEvent {
  type: string;
  target: unknown;
  pointerId?: number;
  key?: string;
  ctrlKey?: boolean;
  metaKey?: boolean;
  altKey?: boolean;
  swallowed: boolean;
  preventDefault(): void;
  stopImmediatePropagation(): void;
}

/** A list with rows at the given tops, its document and a settable clock. */
function fixture(rowTops: number[]) {
  const listeners = new Map<string, Listener[]>();
  const doc = {
    addEventListener: (type: string, fn: Listener) => listeners.set(type, [...(listeners.get(type) ?? []), fn]),
    removeEventListener: (type: string, fn: Listener) =>
      listeners.set(type, (listeners.get(type) ?? []).filter((entry) => entry !== fn)),
  };
  const list = {
    ownerDocument: doc,
    children: [] as Array<{ offsetTop: number; parentElement: unknown }>,
    parentElement: null,
    contains(node: unknown): boolean {
      for (let at = node as { parentElement?: unknown } | null; at; at = at.parentElement as typeof at) {
        if (at === list) return true;
      }
      return false;
    },
  };
  list.children = rowTops.map((offsetTop) => ({ offsetTop, parentElement: list }));
  const clock = { now: 10_000 };
  const guard = createShiftGuard(list as unknown as HTMLElement, () => clock.now);
  const fire = (type: string, init: Partial<FakeEvent>): FakeEvent => {
    const event: FakeEvent = {
      type,
      target: null,
      swallowed: false,
      preventDefault() {
        this.swallowed = true;
      },
      stopImmediatePropagation() {
        this.swallowed = true;
      },
      ...init,
    };
    for (const fn of listeners.get(type) ?? []) fn(event);
    return event;
  };
  return { list, guard, clock, fire, listeners };
}

const tick = () => new Promise((resolve) => setTimeout(resolve, 0));

test("a press on a row that just moved on its own is swallowed with its click", async () => {
  const { list, guard, clock, fire } = fixture([0, 40]);
  guard.measure();
  list.children[1]!.offsetTop = 80;
  guard.measure();
  clock.now += 100;
  const cell = { parentElement: list.children[1] };
  assert.equal(fire("pointerdown", { target: cell, pointerId: 1 }).swallowed, true);
  fire("pointerup", { target: cell, pointerId: 1 });
  await tick();
  assert.equal(fire("click", { target: cell }).swallowed, true, "a touch's click, a task after pointerup");
  assert.equal(fire("click", { target: cell }).swallowed, false);
});

test("a row that did not move, or moved long enough ago, takes the press", () => {
  const { list, guard, clock, fire } = fixture([0, 40]);
  guard.measure();
  list.children[1]!.offsetTop = 41;
  guard.measure();
  assert.equal(fire("pointerdown", { target: list.children[1], pointerId: 1 }).swallowed, false);
  list.children[0]!.offsetTop = 30;
  clock.now += OWN_INPUT_WINDOW_MS + 1;
  guard.measure();
  clock.now += MOVED_ROW_PRESS_DELAY_MS;
  assert.equal(fire("pointerdown", { target: list.children[0], pointerId: 2 }).swallowed, false);
});

test("a move right after the owner's own press or shortcut is theirs, not a shift", () => {
  const { list, guard, clock, fire } = fixture([0, 40]);
  guard.measure();
  fire("keydown", { target: list, key: "j" });
  list.children[0]!.offsetTop = 40;
  guard.measure();
  clock.now += 50;
  assert.equal(fire("pointerdown", { target: list.children[0], pointerId: 1 }).swallowed, false);
});

test("typing into a field is not the owner's move; Enter is", () => {
  const { list, guard, clock, fire } = fixture([0, 40]);
  const input = { tagName: "INPUT", isContentEditable: false };
  guard.measure();
  fire("keydown", { target: input, key: "a" });
  list.children[0]!.offsetTop = 40;
  guard.measure();
  assert.equal(fire("pointerdown", { target: list.children[0], pointerId: 1 }).swallowed, true);
  clock.now += 1_000;
  fire("keydown", { target: input, key: "Enter" });
  list.children[1]!.offsetTop = 80;
  guard.measure();
  assert.equal(fire("pointerdown", { target: list.children[1], pointerId: 2 }).swallowed, false);
});

test("a row that arrives after the first reading counts as moved; the first reading never does", () => {
  const { list, guard, clock, fire } = fixture([0]);
  guard.measure();
  assert.equal(fire("pointerdown", { target: list.children[0], pointerId: 1 }).swallowed, false);
  clock.now += OWN_INPUT_WINDOW_MS + 1;
  list.children.unshift({ offsetTop: 0, parentElement: list });
  guard.measure();
  assert.equal(fire("pointerdown", { target: list.children[0], pointerId: 2 }).swallowed, true);
});

test("dispose removes every listener", () => {
  const { guard, listeners } = fixture([0]);
  guard.dispose();
  for (const fns of listeners.values()) assert.equal(fns.length, 0);
});

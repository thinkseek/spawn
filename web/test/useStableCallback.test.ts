// useStableCallback (#624), driven by react-dom/client under `act`. The test
// components render nothing, so the host needs no DOM: a container object and
// the two window/document reads React makes on commit are enough. No package
// is added (react-dom is the app's own).
import assert from "node:assert/strict";
import { test } from "node:test";

Object.assign(globalThis, {
  IS_REACT_ACT_ENVIRONMENT: true,
  window: { event: undefined, HTMLIFrameElement: class {} },
  document: { activeElement: null },
});

const React = (await import("react")).default;
const { createRoot } = await import("react-dom/client");
const { useStableCallback } = await import("../src/hooks/useStableCallback.ts");

const h = React.createElement;

function host() {
  const container: Record<string, unknown> = {
    nodeType: 1,
    nodeName: "DIV",
    tagName: "DIV",
    namespaceURI: "http://www.w3.org/1999/xhtml",
    addEventListener() {},
    removeEventListener() {},
  };
  container.ownerDocument = { nodeType: 9, addEventListener() {}, removeEventListener() {}, documentElement: container };
  const root = createRoot(container as unknown as Element);
  return {
    render: (element: ReturnType<typeof h>) => React.act(async () => root.render(element)),
    unmount: () => React.act(async () => root.unmount()),
  };
}

test("the returned function is the same object on every render", async () => {
  const seen: Array<(n: number) => number> = [];
  function Probe({ k }: { k: number }) {
    seen.push(useStableCallback((n: number) => n + k));
    return null;
  }
  const { render, unmount } = host();
  for (let k = 0; k < 6; k += 1) await render(h(Probe, { k }));
  await unmount();
  assert.ok(seen.length >= 6);
  for (const fn of seen) assert.ok(Object.is(fn, seen[0]));
  // ...and it calls the last render's closure.
  assert.equal(seen[0]!(100), 105);
});

test("a child's useLayoutEffect calls the current render's callback", async () => {
  const calls: Array<[string, number]> = [];
  function Child({ onCommit, tag }: { onCommit: (tag: number) => void; tag: number }) {
    React.useLayoutEffect(() => {
      onCommit(tag);
    }, [onCommit, tag]);
    return null;
  }
  function Parent({ label, tag }: { label: string; tag: number }) {
    const onCommit = useStableCallback((seen: number) => {
      calls.push([label, seen]);
    });
    return h(Child, { onCommit, tag });
  }
  const { render, unmount } = host();
  await render(h(Parent, { label: "first", tag: 1 }));
  await render(h(Parent, { label: "second", tag: 2 }));
  await render(h(Parent, { label: "third", tag: 3 }));
  await unmount();
  assert.deepEqual(calls, [
    ["first", 1],
    ["second", 2],
    ["third", 3],
  ]);
});

test("arguments and the return value pass through", async () => {
  let stable: ((a: number, b: string) => string) | null = null;
  function Probe({ suffix }: { suffix: string }) {
    stable = useStableCallback((a: number, b: string) => `${a}:${b}:${suffix}`);
    return null;
  }
  const { render, unmount } = host();
  await render(h(Probe, { suffix: "x" }));
  await render(h(Probe, { suffix: "y" }));
  assert.equal(stable!(7, "b"), "7:b:y");
  await unmount();
});
